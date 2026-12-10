//! Windows resources for `ime-settings.exe`: the Pyn icon, a VERSIONINFO block whose version is
//! `PYN_RELEASE_VERSION` when packaging a release (else the crate version) and an application
//! manifest. Everything after `binary_info` is shared verbatim with the ime-server and ime-tsf
//! build scripts.
use std::path::{Path, PathBuf};
use std::process::Command;

/// Common Controls 6 (themed controls, current-style file dialogs) and per-monitor v2 DPI
/// awareness (`PerMonitor` / `true/pm` on Windows 10 builds that predate v2). `main` still calls
/// `SetProcessDpiAwarenessContext`; once the manifest has set the awareness that call just fails
/// harmlessly. `asInvoker`: never ask for elevation.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#;

fn binary_info() -> BinaryInfo {
    BinaryInfo {
        original_filename: "ime-settings.exe",
        description: "Pyn 输入法设置",
        is_dll: false,
        manifest: Some(MANIFEST),
    }
}

const PRODUCT_NAME: &str = "Pyn 输入法";
const COMPANY_NAME: &str = "Pyn";

struct BinaryInfo {
    original_filename: &'static str,
    description: &'static str,
    is_dll: bool,
    /// Application manifest to embed as an RT_MANIFEST resource, if any.
    manifest: Option<&'static str>,
}

fn find_windows_kit_rc() -> Option<PathBuf> {
    let pf86 = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let bin_root = pf86.join("Windows Kits").join("10").join("bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&bin_root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    versions.sort();
    // rc.exe runs on the build host; the .res it writes is architecture neutral.
    let host_arch = if std::env::var("HOST").is_ok_and(|h| h.starts_with("aarch64")) {
        "arm64"
    } else {
        "x64"
    };
    [host_arch, "x64", "x86"].into_iter().find_map(|arch| {
        versions
            .iter()
            .rev()
            .map(|v| v.join(arch).join("rc.exe"))
            .find(|p| p.is_file())
    })
}

/// Version shown in the file properties: the published version when packaging a release
/// (`PYN_RELEASE_VERSION`, also used by `ime_ipc::updater::CURRENT_VERSION`), else the crate's.
fn display_version() -> String {
    println!("cargo:rerun-if-env-changed=PYN_RELEASE_VERSION");
    let raw = std::env::var("PYN_RELEASE_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap_or_default());
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    // Keep only characters that are safe inside an RC string literal.
    bare.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        .collect()
}

/// `1.2.3-rc.1+dev.4` -> `1,2,3,0` for the binary FILEVERSION / PRODUCTVERSION fields.
fn numeric_version(version: &str) -> String {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = [0u16; 4];
    for (slot, piece) in parts.iter_mut().zip(core.split('.')) {
        let digits: String = piece.chars().take_while(char::is_ascii_digit).collect();
        *slot = digits
            .parse::<u32>()
            .map_or(0, |n| n.min(u32::from(u16::MAX)) as u16);
    }
    format!("{},{},{},{}", parts[0], parts[1], parts[2], parts[3])
}

fn resource_script(icon: Option<&Path>, manifest: Option<&Path>) -> String {
    let version = display_version();
    let numeric = numeric_version(&version);
    let mut flags = 0u32;
    if std::env::var("PROFILE").as_deref() == Ok("debug") {
        flags |= 0x1; // VS_FF_DEBUG
    }
    if version.contains('-') {
        flags |= 0x2; // VS_FF_PRERELEASE
    }
    let info = binary_info();
    let file_type = if info.is_dll { "0x2" } else { "0x1" }; // VFT_DLL / VFT_APP
    let original_filename = info.original_filename;
    let description = info.description;
    let internal_name = original_filename
        .rsplit_once('.')
        .map_or(original_filename, |(stem, _)| stem);
    // UTF-8 source (Chinese strings): rc.exe honours the pragma, llvm-rc gets `/C 65001`.
    let mut rc = String::from("#pragma code_page(65001)\n");
    if let Some(icon) = icon {
        let icon_fwd = icon.to_string_lossy().replace('\\', "/");
        rc.push_str(&format!("1 ICON \"{icon_fwd}\"\n"));
    }
    if let Some(manifest) = manifest {
        // RT_MANIFEST (24): resource ID 1 is read when a process starts, ID 2 when a DLL loads.
        let manifest_fwd = manifest.to_string_lossy().replace('\\', "/");
        let id = if info.is_dll { 2 } else { 1 };
        rc.push_str(&format!("{id} 24 \"{manifest_fwd}\"\n"));
    }
    rc.push_str(&format!(
        r#"1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEFLAGSMASK 0x3F
FILEFLAGS {flags:#x}
FILEOS 0x40004
FILETYPE {file_type}
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "080404B0"
    BEGIN
      VALUE "CompanyName", "{COMPANY_NAME}"
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "{internal_name}"
      VALUE "OriginalFilename", "{original_filename}"
      VALUE "ProductName", "{PRODUCT_NAME}"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0804, 1200
  END
END
"#
    ));
    rc
}

/// Compiles the icon, VERSIONINFO and (optional) manifest resources into
/// `<OUT_DIR>/<res_name>.res` for MSVC targets.
fn compile_resources(res_name: &str) -> Option<PathBuf> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return None;
    }
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    let ico_path = manifest_dir
        .parent()?
        .parent()?
        .join("assets")
        .join("pyn.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR")?);
    let rc_path = out_dir.join(format!("{res_name}.rc"));
    let res_path = out_dir.join(format!("{res_name}.res"));
    let icon = Some(ico_path.as_path()).filter(|p| p.is_file());
    let manifest = binary_info().manifest.map(|xml| {
        let path = out_dir.join(format!("{res_name}.manifest"));
        std::fs::write(&path, xml).expect("failed to write .manifest file");
        path
    });
    std::fs::write(&rc_path, resource_script(icon, manifest.as_deref()))
        .expect("failed to write .rc file");

    let status = if let Some(rc_exe) = find_windows_kit_rc() {
        Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status()
            .expect("failed to execute rc.exe")
    } else {
        Command::new("llvm-rc")
            .args(["/C", "65001"])
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status()
            .expect("neither Windows Kits rc.exe nor llvm-rc found")
    };
    assert!(
        status.success(),
        "resource compiler failed for {}",
        rc_path.display()
    );
    Some(res_path)
}

fn main() {
    if let Some(res_path) = compile_resources("ime_settings_res") {
        println!(
            "cargo:rustc-link-arg-bin=ime-settings={}",
            res_path.display()
        );
    }
}
