//! Gives the programs their icon, and the details Windows shows under Properties.

use std::path::Path;

const PROGRAMS: [(&str, &str, &str, &str); 7] = [
    ("officina-gui", "upscaler", "Officina", "Officina"),
    ("officina", "upscaler", "Officina", "Officina, command line"),
    ("officina-daemon", "upscaler", "Officina", "Officina, link to the Nuntius phone app"),
    ("cubiculum", "cubiculum", "Cubiculum", "Cubiculum"),
    ("cubiculum-cli", "cubiculum", "Cubiculum", "Cubiculum, command line"),
    ("archivum", "archivum", "Archivum", "Archivum"),
    ("archivum-cli", "archivum", "Archivum", "Archivum, command line"),
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icons");
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("Cargo sets {name}"));
    let version = var("CARGO_PKG_VERSION");
    let numbers = ["MAJOR", "MINOR", "PATCH"].map(|n| var(&format!("CARGO_PKG_VERSION_{n}"))).join(",");
    for (program, icon, product, description) in PROGRAMS {
        let icon = Path::new(&var("CARGO_MANIFEST_DIR")).join("assets/icons").join(format!("{icon}.ico")).display().to_string().replace('\\', "/");
        // 040904B0: US English, Unicode. Windows shows the first icon.
        let resource = format!(
            r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "{program}"
      VALUE "OriginalFilename", "{program}.exe"
      VALUE "ProductName", "{product}"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 0x4B0
  END
END
"#
        );
        let file = Path::new(&var("OUT_DIR")).join(format!("{program}.rc"));
        std::fs::write(&file, resource).expect("the build folder can be written to");
        embed_resource::compile_for(&file, [program], embed_resource::NONE).manifest_required().expect("the Windows SDK's resource compiler works");
    }
}
