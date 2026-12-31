# Packs Officina, Cubiculum and Archivum into one zip each, from a finished release build,
# optionally Authenticode-signing binaries and emitting a signed update manifest.json.
# usage: pwsh scripts/package.ps1 -Tag v1.0.0 [-Build target/release] [-Out .] [-RepoUrl https://github.com/owner/repo]
param(
    [Parameter(Mandatory)] [string] $Tag,
    [string] $Build = "target/release",
    [string] $Out = ".",
    [string] $RepoUrl = ""
)
$ErrorActionPreference = "Stop"

# Without the Visual C++ runtime the programs don't start, and a new PC may not have it.
$vs = & "${env:ProgramFiles(x86)}/Microsoft Visual Studio/Installer/vswhere.exe" -latest -products * -property installationPath
$crt = Get-Item "$vs/VC/Redist/MSVC/14*/x64/Microsoft.VC*.CRT" | Sort-Object FullName | Select-Object -Last 1
if (-not $crt) { throw "The Visual C++ runtime files were not found in $vs" }
$runtime = "msvcp140.dll", "msvcp140_1.dll", "vcruntime140.dll", "vcruntime140_1.dll" | ForEach-Object { "$crt/$_" }

$licences = Join-Path ([IO.Path]::GetTempPath()) "THIRD-PARTY-LICENCES-$([guid]::NewGuid().ToString('N')).txt"
New-Item -ItemType Directory -Force $Out | Out-Null

$suiteBinaries = @("officina-gui.exe", "officina.exe", "officina-daemon.exe", "cubiculum.exe", "cubiculum-cli.exe", "archivum.exe", "archivum-cli.exe")
# Versions before 1.2.0 refuse a manifest with names in "binaries" that they don't know. New programs go here.
$laterBinaries = @("archivum.exe", "archivum-cli.exe")

function Sign-SuiteBinaries {
    $signEndpoint = $env:SIGNING_ENDPOINT
    $certSha1 = $env:SIGNTOOL_CERT_SHA1
    if (-not $signEndpoint -and -not $certSha1) {
        Write-Host "Skipping Authenticode signing (SIGNING_ENDPOINT / SIGNTOOL_CERT_SHA1 not set)."
        return
    }
    $signtool = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if (-not $signtool) {
        $kit = Get-ChildItem "${env:ProgramFiles(x86)}/Windows Kits/10/bin/*/x64/signtool.exe" -ErrorAction SilentlyContinue | Sort-Object FullName | Select-Object -Last 1
        if ($kit) { $signtool = $kit.FullName }
    }
    else {
        $signtool = $signtool.Source
    }
    if (-not $signtool) {
        Write-Warning "signtool.exe was not found; skipping Authenticode signing."
        return
    }
    foreach ($bin in $suiteBinaries) {
        $path = Join-Path $Build $bin
        if (-not (Test-Path $path)) { continue }
        if ($certSha1) {
            & $signtool sign /fd SHA256 /sha1 $certSha1 /tr http://timestamp.digicert.com /td SHA256 $path
            if ($LASTEXITCODE) { throw "signtool failed for $bin" }
        }
        elseif ($signEndpoint -and $env:SIGNING_DLIB -and $env:SIGNING_METADATA) {
            & $signtool sign /v /fd SHA256 /tr http://timestamp.acs.microsoft.com /td SHA256 /dlib $env:SIGNING_DLIB /dmdf $env:SIGNING_METADATA $path
            if ($LASTEXITCODE) { throw "Trusted Signing failed for $bin" }
        }
    }
}

function Emit-UpdateManifest {
    $version = ($Tag -replace '^v', '')
    $publishedUnix = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $baseUrl = if ($RepoUrl) {
        "$($RepoUrl.TrimEnd('/'))/releases/download/$Tag"
    }
    elseif ($env:GITHUB_REPOSITORY) {
        "https://github.com/$($env:GITHUB_REPOSITORY)/releases/download/$Tag"
    }
    else {
        "https://github.com/seninhas/upscaller/releases/download/$Tag"
    }

    $officinaZip = Join-Path $Out "officina-$Tag-win64.zip"
    $zipHash = @{}
    foreach ($app in "officina", "cubiculum", "archivum") {
        $zip = Join-Path $Out "$app-$Tag-win64.zip"
        if (Test-Path $zip) { $zipHash[$app] = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLowerInvariant() }
    }

    $binEntries = @()
    $laterEntries = @()
    foreach ($bin in $suiteBinaries) {
        $path = Join-Path $Build $bin
        if (-not (Test-Path $path)) { continue }
        $hash = (Get-FileHash -Algorithm SHA256 -Path $path).Hash.ToLowerInvariant()
        $size = (Get-Item $path).Length
        $entry = [ordered]@{
            name     = $bin
            sha256   = $hash
            full_url = "$baseUrl/$bin"
            size     = $size
        }
        $app = $bin -replace '(-.*)?\.exe$', ''
        if ($zipHash[$app]) {
            $entry["archive_url"] = "$baseUrl/$app-$Tag-win64.zip"
            $entry["archive_sha256"] = $zipHash[$app]
        }
        if ($laterBinaries -contains $bin) { $laterEntries += $entry } else { $binEntries += $entry }
    }

    $fallbackArchive = $null
    if ($zipHash["officina"]) {
        $fallbackArchive = [ordered]@{
            url    = "$baseUrl/officina-$Tag-win64.zip"
            sha256 = $zipHash["officina"]
            size   = (Get-Item $officinaZip).Length
        }
    }

    $manifest = [ordered]@{
        version        = $version
        published_unix = $publishedUnix
        binaries       = $binEntries
        later          = $laterEntries
    }
    if ($fallbackArchive) {
        $manifest["fallback_archive"] = $fallbackArchive
    }

    $manifestPath = Join-Path $Out "manifest.json"
    $json = $manifest | ConvertTo-Json -Depth 6
    [IO.File]::WriteAllText($manifestPath, "$json`n", [Text.UTF8Encoding]::new($false))
    Write-Host "Wrote update manifest: $manifestPath"

    if ($env:ED25519_UPDATE_KEY) {
        $officinaCli = Join-Path $Build "officina.exe"
        if (-not (Test-Path $officinaCli)) {
            throw "ED25519_UPDATE_KEY is set, but $officinaCli was not found to sign manifest.json"
        }
        $sigPath = & $officinaCli update --sign-manifest $manifestPath
        if ($LASTEXITCODE) { throw "Signing manifest.json failed" }
        Write-Host "Wrote detached Ed25519 signature: $sigPath"
    }
    else {
        Write-Host "Skipping manifest.json.sig (ED25519_UPDATE_KEY not set)."
    }
}

function New-Package([string] $Name, [string[]] $Programs, [hashtable] $Files) {
    $stage = Join-Path ([IO.Path]::GetTempPath()) "stage-$Name-$([guid]::NewGuid().ToString('N'))"
    try {
        New-Item -ItemType Directory $stage | Out-Null
        foreach ($p in $Programs) { Copy-Item "$Build/$p" $stage }
        # Every binary links the upscaler library (which includes ort/DirectML), so DirectML.dll ships with every package.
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

    Sign-SuiteBinaries

    New-Package "officina" @("officina-gui.exe", "officina.exe", "officina-daemon.exe") @{
        "README.md"                     = "README.md"
        "docs/archivum.md"              = "docs/archivum.md"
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
    New-Package "archivum" @("archivum.exe", "archivum-cli.exe") @{
        "README-archivum.md" = "docs/archivum.md"
    }

    Emit-UpdateManifest
}
finally {
    Remove-Item -Force -ErrorAction SilentlyContinue $licences
}
