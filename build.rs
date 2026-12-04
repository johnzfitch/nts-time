// Windows resources (icon, version information, manifest) and a safer DLL search order.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=resources/nts-time.manifest");
    println!("cargo:rerun-if-changed=assets/installer-icons/ico");
    println!("cargo:rerun-if-changed=assets/installer-icons/imagelist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // Statically imported DLLs that are not KnownDLLs are otherwise looked up in the
    // program's own directory first. The installer is usually started from Downloads and then
    // elevated, so a DLL planted there must not be loaded: System32 only.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }

    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    parts.resize(4, 0);
    let numeric = parts
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // rc.exe wants backslashes doubled inside string literals.
    let path = |p: PathBuf| p.display().to_string().replace('\\', "\\\\");
    let rc = format!(
        r#"#include <winver.h>

// IDI_APP_LOGO from assets/installer-icons/resource_ids.h: the lowest icon ID, so it is the
// icon Explorer, the taskbar and Settings > Apps ("nts-time.exe,0") show.
101 ICON "{icon}"
1 24 "{manifest}"

// The window's header icons once setup or uninstall has finished, and its row icons
// (IDB_IMAGELIST_20 to _48: the strips for 100 % to 200 % scaling).
116 ICON "{kit}\\ico\\status_success.ico"
117 ICON "{kit}\\ico\\status_warning.ico"
118 ICON "{kit}\\ico\\status_error.ico"
202 BITMAP "{kit}\\imagelist\\imagelist-20.bmp"
203 BITMAP "{kit}\\imagelist\\imagelist-24.bmp"
204 BITMAP "{kit}\\imagelist\\imagelist-32.bmp"
205 BITMAP "{kit}\\imagelist\\imagelist-48.bmp"

VS_VERSION_INFO VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEFLAGSMASK VS_FFI_FILEFLAGSMASK
FILEFLAGS 0
FILEOS VOS_NT_WINDOWS32
FILETYPE VFT_APP
FILESUBTYPE VFT2_UNKNOWN
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "nts-time contributors"
            VALUE "FileDescription", "nts-time: NTS-authenticated clock sync"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "nts-time"
            VALUE "LegalCopyright", "MIT OR Apache-2.0"
            VALUE "OriginalFilename", "nts-time.exe"
            VALUE "ProductName", "nts-time"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#,
        icon = path(
            root.join("assets")
                .join("installer-icons")
                .join("ico")
                .join("app_logo.ico")
        ),
        manifest = path(root.join("resources").join("nts-time.manifest")),
        kit = path(root.join("assets").join("installer-icons")),
    );
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("nts-time.rc");
    std::fs::write(&out, rc).unwrap();
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
