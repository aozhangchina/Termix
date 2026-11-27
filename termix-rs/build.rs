//! 把图标与版本信息编译成 .res 并链进 exe（不引入第三方 crate）
//!
//! 只用 Windows SDK 的 rc.exe：先找环境变量 RC_EXE，再扫 Windows Kits 取最高版本，
//! 最后退回 PATH 里的 rc / llvm-rc。找不到就跳过（exe 仍可构建，只是没有图标）。

use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RC_EXE") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }

    // Windows Kits\10\bin\<版本>\x64\rc.exe，取版本号最大的
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(rd) = std::fs::read_dir(kits) {
        let mut best: Option<(Vec<u32>, PathBuf)> = None;
        for e in rd.flatten() {
            let p = e.path();
            let ver: Vec<u32> = e
                .file_name()
                .to_string_lossy()
                .split('.')
                .filter_map(|s| s.parse().ok())
                .collect();
            for arch in ["x64", "x86"] {
                let rc = p.join(arch).join("rc.exe");
                if rc.is_file() && best.as_ref().is_none_or(|(v, _)| ver > *v) {
                    best = Some((ver.clone(), rc));
                }
            }
        }
        if let Some((_, rc)) = best {
            return Some(rc);
        }
    }

    for name in ["rc.exe", "llvm-rc.exe", "rc", "llvm-rc"] {
        let mut c = Command::new(name);
        c.arg("/?").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if c.status().is_ok() {
            return Some(PathBuf::from(name));
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/termix.rc");
    println!("cargo:rerun-if-changed=assets/termix.ico");

    if !cfg!(windows) {
        return;
    }

    let Some(rc) = find_rc() else {
        println!("cargo:warning=没找到 rc.exe，跳过图标资源（exe 将使用默认图标）");
        return;
    };

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let res = out.join("termix.res");
    let script = std::env::current_dir().expect("cwd").join("assets/termix.rc");


    let script_s = script.to_string_lossy().to_string();

    // 第一次用 UTF-8 脚本（含中文说明），失败则退回纯 ASCII 版本
    let res_s = res.to_string_lossy().to_string();
    let ok = Command::new(&rc)
        .args(["/nologo", "/fo", &res_s, &script_s])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !ok {
        let ascii = out.join("termix_ascii.rc");
        let ico = std::env::current_dir().unwrap().join("assets/termix.ico");
        let text = format!(
            "1 ICON \"{}\"\n\
             1 VERSIONINFO\nFILEVERSION 0,1,0,0\nPRODUCTVERSION 0,1,0,0\n\
             FILEOS 0x40004L\nFILETYPE 0x1L\nBEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n\
             \x20   BLOCK \"080404B0\"\n    BEGIN\n\
             \x20     VALUE \"FileDescription\", \"Termix - SSH/SFTP Workspace\"\n\
             \x20     VALUE \"ProductName\", \"Termix\"\n\
             \x20     VALUE \"FileVersion\", \"0.1.0\"\n\
             \x20     VALUE \"OriginalFilename\", \"Termix.exe\"\n    END\n  END\n\
             \x20 BLOCK \"VarFileInfo\"\n  BEGIN\n    VALUE \"Translation\", 0x804, 1200\n  END\nEND\n",
            ico.to_string_lossy()
        );
        let _ = std::fs::write(&ascii, text);
        let ok2 = Command::new(&rc)
            .args(["/nologo", "/fo", &res_s, &ascii.to_string_lossy()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok2 {
            println!("cargo:warning=rc.exe 编译资源失败，继续构建（无图标）");
            return;
        }
    }

    println!("cargo:rustc-link-arg-bins={}", res.display());
}
