# Packs Officina and Cubiculum into one zip each, from a finished release build.
# usage: pwsh scripts/package.ps1 -Tag v1.0.0 [-Build target/release] [-Out .]
param([Parameter(Mandatory)] [string] $Tag, [string] $Build = "target/release", [string] $Out = ".")
$ErrorActionPreference = "Stop"

# Without the Visual C++ runtime the programs don't start, and a new PC may not have it.
$vs = & "${env:ProgramFiles(x86)}/Microsoft Visual Studio/Installer/vswhere.exe" -latest -products * -property installationPath
$crt = Get-Item "$vs/VC/Redist/MSVC/14*/x64/Microsoft.VC*.CRT" | Sort-Object FullName | Select-Object -Last 1
if (-not $crt) { throw "The Visual C++ runtime files were not found in $vs" }
$runtime = "msvcp140.dll", "msvcp140_1.dll", "vcruntime140.dll", "vcruntime140_1.dll" | ForEach-Object { "$crt/$_" }

$licences = Join-Path ([IO.Path]::GetTempPath()) "THIRD-PARTY-LICENCES-$([guid]::NewGuid().ToString('N')).txt"
New-Item -ItemType Directory -Force $Out | Out-Null

function New-Package([string] $Name, [string[]] $Programs, [hashtable] $Files) {
    $stage = Join-Path ([IO.Path]::GetTempPath()) "stage-$Name-$([guid]::NewGuid().ToString('N'))"
    try {
        New-Item -ItemType Directory $stage | Out-Null
        foreach ($p in $Programs) { Copy-Item "$Build/$p" $stage }
        # Every binary links the upscaler library (which includes ort/DirectML), so DirectML.dll ships with both packages.
        Copy-Item (@("$Build/DirectML.dll") + $runtime + "officina.example.toml") $stage
        Copy-Item $licences "$stage/THIRD-PARTY-LICENCES.txt"
        Copy-Item "LICENSE" "$stage/LICENSE.txt"
        foreach ($to in $Files.Keys) {
            New-Item -ItemType Directory -Force (Split-Path "$stage/$to") | Out-Null
            Copy-Item $Files[$to] "$stage/$to"
        }
        foreach ($opt in @("span2x-tensorrt.onnx", "span2x-directml.onnx")) {
            if (Test-Path "assets/onnx/$opt") {
                New-Item -ItemType Directory -Force "$stage/models" | Out-Null
                Copy-Item "assets/onnx/$opt" "$stage/models/$opt"
            }
        }
        Compress-Archive -Path "$stage/*" -DestinationPath "$Out/$Name-$Tag-win64.zip" -Force
    }
    finally {
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $stage
    }
}

try {
    if (Get-Command cargo-deny -ErrorAction SilentlyContinue) {
        cargo deny check licenses advisories bans sources
        if ($LASTEXITCODE) { throw "Supply-chain and license check (cargo deny) failed" }
    }

    python scripts/licences.py $licences
    if ($LASTEXITCODE) { throw "Collecting third-party licenses failed" }

    New-Package "officina" @("officina-gui.exe", "officina.exe", "officina-daemon.exe") @{
        "README.md"                     = "README.md"
        "docs/cubiculum.md"             = "docs/cubiculum.md"
        "docs/image-upscaling.md"       = "docs/image-upscaling.md"
        "docs/web-download.md"          = "docs/web-download.md"
        "assets/onnx/README.md"         = "assets/onnx/README.md"
        "models/span4x-tensorrt.onnx"   = "assets/onnx/span4x-tensorrt.onnx"
        "models/span4x-directml.onnx"   = "assets/onnx/span4x-directml.onnx"
        "models/span4x-rgb.onnx"        = "assets/onnx/span4x-rgb.onnx"
        "models/realesrgan-x4plus.onnx" = "assets/onnx/realesrgan-x4plus.onnx"
    }
    # On its own. Unpacked into Officina's folder, each finds the other.
    New-Package "cubiculum" @("cubiculum.exe", "cubiculum-cli.exe") @{
        "README-cubiculum.md"           = "docs/cubiculum.md"
        "docs/cubiculum.md"             = "docs/cubiculum.md"
        "docs/ai-editing.md"            = "docs/ai-editing.md"
        "assets/onnx/README.md"         = "assets/onnx/README.md"
        # For its finishing steps.
        "models/span4x-tensorrt.onnx"   = "assets/onnx/span4x-tensorrt.onnx"
        "models/span4x-directml.onnx"   = "assets/onnx/span4x-directml.onnx"
        "models/span4x-rgb.onnx"        = "assets/onnx/span4x-rgb.onnx"
    }
}
finally {
    Remove-Item -Force -ErrorAction SilentlyContinue $licences
}
