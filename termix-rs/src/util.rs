//! 路径与格式化小工具

pub fn normalize(path: &str, home: &str) -> String {
    let p = path.trim();
    if p.is_empty() {
        return home.to_string();
    }
    if p == "~" {
        return home.to_string();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return join(home, rest);
    }
    if p.starts_with('/') {
        return collapse(p);
    }
    join(home, p)
}

pub fn collapse(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

pub fn join(dir: &str, name: &str) -> String {
    if name.starts_with('/') {
        return collapse(name);
    }
    if dir.is_empty() || dir == "/" {
        return format!("/{name}");
    }
    collapse(&format!("{dir}/{name}"))
}

pub fn parent(p: &str) -> String {
    let p = p.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => p[..i].to_string(),
    }
}

/// 递归列出一个本地目录：(相对目录列表, (本地文件, 相对路径) 列表)
///
/// 目录按层级先序返回（父目录一定在子目录前面），方便建远端目录时直接照着建。
/// 符号链接不跟随，避免软链成环把整盘拖进来。
pub fn collect_tree(root: &std::path::Path) -> Result<(Vec<String>, Vec<(std::path::PathBuf, String)>), String> {
    fn go(
        dir: &std::path::Path,
        rel: &str,
        dirs: &mut Vec<String>,
        files: &mut Vec<(std::path::PathBuf, String)>,
    ) -> std::io::Result<()> {
        let mut items: Vec<std::fs::DirEntry> =
            std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
        items.sort_by_key(|e| e.file_name());
        for it in items {
            let Ok(ft) = it.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let name = it.file_name().to_string_lossy().to_string();
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if ft.is_dir() {
                dirs.push(child.clone());
                go(&it.path(), &child, dirs, files)?;
            } else if ft.is_file() {
                files.push((it.path(), child));
            }
        }
        Ok(())
    }

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    go(root, "", &mut dirs, &mut files).map_err(|e| format!("读取本地目录失败：{e}"))?;
    Ok((dirs, files))
}

/// 本地相对路径（`a/b/c.txt`，统一用 `/`）转成当前系统路径
pub fn to_local(root: &std::path::Path, rel: &str) -> std::path::PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

pub fn basename(p: &str) -> String {
    let p = p.trim_end_matches('/');
    match p.rfind('/') {
        Some(i) => p[i + 1..].to_string(),
        None => p.to_string(),
    }
}

/// 把路径/文件名转成可直接粘进 shell 的形式（含空格等特殊字符时加单引号）
pub fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '@' | '+' | ':' | ',' | '=')
        });
    if safe {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub fn fmt_size(bytes: u64, is_dir: bool) -> String {    if is_dir {
        return "—".to_string();
    }
    if bytes == 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut n = bytes as f64;
    let mut i = 0;
    while n >= 1024.0 && i < UNITS.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else if n >= 100.0 {
        format!("{n:.0} {}", UNITS[i])
    } else {
        format!("{n:.1} {}", UNITS[i])
    }
}

pub fn fmt_time(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    use chrono::{DateTime, Local, TimeZone};
    let dt: DateTime<Local> = match Local.timestamp_opt(ts, 0) {
        chrono::LocalResult::Single(d) => d,
        _ => return String::new(),
    };
    let now = Local::now();
    if dt.format("%Y").to_string() == now.format("%Y").to_string() {
        dt.format("%m-%d %H:%M").to_string()
    } else {
        dt.format("%Y-%m-%d").to_string()
    }
}

pub fn fmt_perm(mode: u32) -> String {
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    bits.iter()
        .map(|(m, c)| if mode & m != 0 { *c } else { '-' })
        .collect()
}

/* ------------------------- 断点续传临时文件 ------------------------- */

/// 源文件签名：修改时间（秒）与大小混合。
///
/// 签名写进 `.part` 文件名，源文件一变就换新名字，旧半截不会接到新文件后面。
/// 只按 mtime 判有个坑：同一秒内改写、或从别处复制时保留了原 mtime 的文件，
/// 大小虽然变了却仍命中同一份 `.part`，续传结果就是「旧内容 + 新尾巴」，
/// 覆盖到目标后看起来像「传了新文件、内容还是旧的」。把 size 混进来即可区分。
pub fn resume_sig(mtime: Option<i64>, size: u64) -> u64 {
    let t = mtime.unwrap_or(0).max(0) as u64;
    t ^ size
        .rotate_left(23)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// 续传起点：只有「确实没传完」才从 part_len 接着写。
///
/// 完整的（或超长的）`.part` 一律返回 0 从头重传，**绝不直接改名**。
/// 一份完整的 `.part` 通常是上次改名失败的残留；直接把它 rename 成目标，
/// 用户选了覆盖、内容却还是旧版本，再下载回来自然是「原来的文件」。
pub fn resume_offset(part_len: u64, total: u64) -> u64 {
    if part_len > 0 && total > 0 && part_len < total {
        part_len
    } else {
        0
    }
}

/// `<文件名>.termix-part-d<签名>`（下载）/ `-u`（上传）
pub fn part_name(name: &str, sig: u64, upload: bool) -> String {
    format!(
        "{name}.termix-part-{}{sig:x}",
        if upload { 'u' } else { 'd' }
    )
}

/// 清理本地同名的过期临时文件；`keep` 是本次要继续用的那个文件名
pub fn clean_local_parts(dir: &std::path::Path, name: &str, keep: &str) {
    let prefix = format!("{name}.termix-part-");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with(&prefix) && n != keep {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// 下载收尾：把**本地** `.part` 临时文件改名为正式文件。
///
/// 抽成公共函数是有原因的：上传的 `.part` 在远端、收尾要用 sftp.rename，
/// 下载的 `.part` 在本地、必须用 std::fs::rename。早先 SSH 下载照抄了上传
/// 那几行，把 `C:\Users\...\xxx.termix-part-*` 当远端路径发给服务器，
/// 必然 SSH_FX_NO_SUCH_FILE(2)，界面报「保存文件失败：[SFTP(2)] no such file」。
/// 现在两条下载路径共用这一个函数，不会再抄错。
pub fn finalize_local_download(
    part: &std::path::Path,
    target: &std::path::Path,
) -> std::io::Result<()> {
    std::fs::rename(part, target).or_else(|_| {
        // Windows 上目标已存在 / 只读时先删再改（同名覆盖已在冲突框里确认过）
        std::fs::remove_file(target).ok();
        std::fs::rename(part, target)
    })
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn signature_depends_on_both_mtime_and_size() {
        let a = resume_sig(Some(1_700_000_000), 4096);
        let b = resume_sig(Some(1_700_000_001), 4096);
        let c = resume_sig(Some(1_700_000_000), 4097);
        assert_ne!(a, b, "时间变了必须换签名");
        assert_ne!(a, c, "同一秒改内容（大小变了）也必须换签名");
        // 没拿到 mtime 时仍由大小决定，且不会与 0 大小撞车
        assert_eq!(resume_sig(None, 4096), resume_sig(Some(0), 4096));
        assert_ne!(resume_sig(None, 4096), resume_sig(None, 4097));
    }

    #[test]
    fn part_name_separates_direction_and_signature() {
        assert_eq!(part_name("a.bin", 0x1f, false), "a.bin.termix-part-d1f");
        assert_eq!(part_name("a.bin", 0x1f, true), "a.bin.termix-part-u1f");
        assert_ne!(part_name("a.bin", 1, false), part_name("a.bin", 2, false));
    }

    /// 回归：「完整的 .part」不能被直接改名当成传完，必须从头重传
    #[test]
    fn complete_part_never_resumes() {
        assert_eq!(resume_offset(0, 100), 0);
        assert_eq!(resume_offset(40, 100), 40, "没传完才续传");
        assert_eq!(resume_offset(100, 100), 0, "完整的 .part 必须重传");
        assert_eq!(resume_offset(120, 100), 0, "超长的 .part 必须重传");
        assert_eq!(resume_offset(40, 0), 0, "源文件大小未知时从头传");
    }

    /// 下载收尾必须是本地改名。这条测试本身不碰 sftp，但它锁死了
    /// 「.part 在本地 → 目标文件出现在本地」的语义，防止再误用远端 rename。
    #[test]
    fn finalize_local_download_moves_part_to_target() {
        let dir = std::env::temp_dir()
            .join(format!("termix-finalize-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("a.bin.termix-part-d1f");
        let target = dir.join("a.bin");
        std::fs::write(&part, b"full content").unwrap();
        finalize_local_download(&part, &target).unwrap();
        assert!(!part.exists(), ".part 应被移走");
        assert_eq!(std::fs::read(&target).unwrap(), b"full content");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_local_download_replaces_existing_target() {
        let dir = std::env::temp_dir()
            .join(format!("termix-finalize-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("a.bin.termix-part-d1f");
        let target = dir.join("a.bin");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&part, b"new").unwrap();
        finalize_local_download(&part, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new", "同名覆盖应生效");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 现场文件名：中文 + `.r` 后缀 + 带签名的 .part，Windows 本地改名要正常
    #[test]
    fn finalize_local_download_handles_cjk_filename() {
        let dir = std::env::temp_dir()
            .join(format!("termix-finalize-cjk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("1.合成杂交种基因型.r.termix-part-d6b06a8d7");
        let target = dir.join("1.合成杂交种基因型.r");
        std::fs::write(&part, b"# full script\r\n").unwrap();
        finalize_local_download(&part, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"# full script\r\n");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
