use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use crate::store;

/// 单个配置文件的大小上限。settings.json 正常只有几 KB，
/// 超过这个值说明文件异常，直接拒绝读入以免撑爆内存。
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

/// 校验一段文本是否为合法的 settings.json。
///
/// 要求：必须是合法 JSON，且**顶层必须是对象**。
/// 顶层为数组/数字/字符串/null 时 Claude Code 无法读取，同样视为非法。
/// 返回美化后的字符串，或错误说明。
pub fn validate_json(text: &str) -> Result<String> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("JSON 格式错误")?;
    if !value.is_object() {
        bail!("顶层必须是 JSON 对象（settings.json 需要 {{...}} 结构）");
    }
    Ok(serde_json::to_string_pretty(&value)?)
}

/// 读取当前 settings.json 的内容。文件不存在时返回空字符串。
///
/// 非 UTF-8 内容会返回错误而不是空字符串——调用方必须据此中止写入，
/// 否则等于在没有任何备份的情况下丢弃原内容。
pub fn read_target() -> Result<String> {
    let path = store::target_path()?;
    if !path.exists() {
        return Ok(String::new());
    }
    let meta = fs::metadata(&path)
        .with_context(|| format!("读取 {} 的元信息失败", path.display()))?;
    if meta.len() > MAX_CONFIG_BYTES {
        bail!(
            "{} 体积异常（{} 字节，超过 {} 上限），已拒绝读取",
            path.display(),
            meta.len(),
            MAX_CONFIG_BYTES
        );
    }
    let mut f = File::open(&path).with_context(|| format!("打开 {} 失败", path.display()))?;
    let mut s = String::new();
    f.read_to_string(&mut s)
        .with_context(|| format!("{} 不是有效的 UTF-8 文本", path.display()))?;
    Ok(s)
}

/// 检测目标是否为软链接。返回 (是否存在, 是否为软链接)。
pub fn inspect_target() -> Result<(bool, bool)> {
    let path = store::target_path()?;
    match fs::symlink_metadata(&path) {
        Ok(meta) => Ok((true, meta.file_type().is_symlink())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((false, false)),
        Err(e) => Err(e).with_context(|| format!("检查 {} 失败", path.display())),
    }
}

/// 解析出真正要写入的路径。
///
/// 若目标是软链接，返回链接指向的真实路径（写入它可保留链接结构）；
/// 否则原样返回目标路径。
pub fn resolve_write_path() -> Result<PathBuf> {
    let path = store::target_path()?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let real = fs::canonicalize(&path).with_context(|| {
                format!(
                    "{} 是软链接，但指向的文件不存在或无法访问",
                    path.display()
                )
            })?;
            Ok(real)
        }
        _ => Ok(path),
    }
}

/// 原子覆写 settings.json。
///
/// 步骤：解析真实路径 -> 写同目录临时文件 -> fsync -> 保留原权限 -> rename 覆盖。
/// rename 在同一目录内是原子操作，任何时刻目标文件都是完整的旧版或新版。
///
/// 目标是软链接时写入链接指向的真实文件，链接结构保持不变。
pub fn atomic_write(content: &str, allow_symlink: bool) -> Result<bool> {
    let display_path = store::target_path()?;
    let (_, is_link) = inspect_target()?;
    if is_link && !allow_symlink {
        bail!(
            "目标 {} 是一个软链接。为避免意外，已中止写入。",
            display_path.display()
        );
    }

    let path = resolve_write_path()?;
    let parent = path.parent().context("目标路径没有父目录")?;
    fs::create_dir_all(parent)?;

    // 记录原权限位；文件不存在时用 0644。
    let mode = match fs::metadata(&path) {
        Ok(m) => m.permissions().mode() & 0o7777,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0o644,
        Err(e) => {
            return Err(e).with_context(|| format!("读取 {} 权限失败", path.display()));
        }
    };

    // 临时文件名带 pid，避免多实例并发时互相踩踏。
    let tmp = parent.join(format!(".settings.json.ccs-{}.tmp", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .with_context(|| format!("创建临时文件 {} 失败", tmp.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }

    // 把权限设成与原文件一致，避免 rename 后权限变化。
    if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("设置 {} 权限失败", tmp.display()));
    }

    // 原子替换。Windows 上 rename 不能覆盖已存在文件，但本项目目标平台是 Linux。
    if let Err(e) = fs::rename(&tmp, &path) {
        // 失败时清理临时文件，避免留下垃圾。
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("原子替换 {} 失败", path.display()));
    }

    // 尽力同步父目录元数据，确保 rename 落盘。
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(is_link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn setup_home(name: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("ccs_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        std::env::set_var("HOME", &base);
        base
    }

    // ---------- JSON 校验 ----------

    #[test]
    fn validate_accepts_object() {
        assert!(validate_json("{\"a\":1}").is_ok());
        assert!(validate_json("{}").is_ok());
    }

    #[test]
    fn validate_rejects_malformed() {
        assert!(validate_json("{\"a\":").is_err());
        assert!(validate_json("not json").is_err());
        assert!(validate_json("").is_err());
    }

    #[test]
    fn validate_rejects_non_object_top_level() {
        // 顶层非对象时 Claude Code 无法读取，必须拒绝。
        assert!(validate_json("[1,2]").is_err());
        assert!(validate_json("123").is_err());
        assert!(validate_json("\"str\"").is_err());
        assert!(validate_json("null").is_err());
        assert!(validate_json("true").is_err());
    }

    #[test]
    fn validate_pretty_prints() {
        let out = validate_json("{\"a\":1}").unwrap();
        assert!(out.contains('\n'), "应格式化为多行");
    }

    // ---------- 读写 ----------

    #[test]
    fn atomic_write_and_read_roundtrip() {
        setup_home("write");
        let content = "{\n  \"model\": \"x\"\n}";
        atomic_write(content, false).unwrap();
        assert_eq!(read_target().unwrap().trim(), content);
    }

    #[test]
    fn atomic_write_leaves_no_temp_file() {
        let base = setup_home("notmp");
        atomic_write("{}", false).unwrap();
        let dir = base.join(".claude");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件，实际: {:?}", leftovers);
    }

    #[test]
    fn atomic_write_preserves_mode() {
        setup_home("mode");
        atomic_write("{}", false).unwrap();
        let p = store::target_path().unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        atomic_write("{\"b\":2}", false).unwrap();
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "权限位应保留");
    }

    #[test]
    fn read_missing_file_returns_empty() {
        setup_home("missing");
        assert_eq!(read_target().unwrap(), "");
    }

    #[test]
    fn read_non_utf8_returns_error_not_empty() {
        // 关键：非 UTF-8 必须报错，绝不能当成空文件，否则会诱发无备份覆写。
        setup_home("nonutf8");
        let p = store::target_path().unwrap();
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, [0x7b, 0xff, 0xfe, 0x7d]).unwrap();
        assert!(read_target().is_err(), "非 UTF-8 应报错");
        assert!(p.exists(), "文件本身应仍存在");
    }

    #[test]
    fn read_oversized_file_is_rejected() {
        setup_home("oversize");
        let p = store::target_path().unwrap();
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let big = vec![b'a'; (MAX_CONFIG_BYTES + 1024) as usize];
        fs::write(&p, &big).unwrap();
        let err = read_target().unwrap_err().to_string();
        assert!(err.contains("体积异常"), "应提示体积异常，实际: {}", err);
    }

    // ---------- 软链接 ----------

    #[test]
    fn symlink_is_detected_and_rejected_by_default() {
        setup_home("symlink");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let real = target.parent().unwrap().join("real.json");
        fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &target).unwrap();

        let (exists, is_link) = inspect_target().unwrap();
        assert!(exists && is_link, "应检测到软链接");
        assert!(atomic_write("{\"x\":1}", false).is_err(), "默认应拒绝");
    }

    #[test]
    fn symlink_write_preserves_link_and_writes_real_file() {
        // 关键：写入应作用于链接指向的真实文件，且链接结构不被破坏。
        setup_home("symlink_keep");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let real = target.parent().unwrap().join("real.json");
        fs::write(&real, "{\"OLD\":true}").unwrap();
        std::os::unix::fs::symlink(&real, &target).unwrap();

        atomic_write("{\"NEW\":true}", true).unwrap();

        assert!(
            fs::symlink_metadata(&target).unwrap().file_type().is_symlink(),
            "软链接结构应保持不变"
        );
        let real_content = fs::read_to_string(&real).unwrap();
        assert!(real_content.contains("NEW"), "真实文件应被更新，实际: {}", real_content);
        assert!(!real_content.contains("OLD"), "旧内容应被替换");
    }

    #[test]
    fn dangling_symlink_write_is_rejected() {
        setup_home("dangling");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let missing = target.parent().unwrap().join("nonexistent.json");
        std::os::unix::fs::symlink(&missing, &target).unwrap();

        let err = atomic_write("{\"x\":1}", true).unwrap_err().to_string();
        assert!(
            err.contains("软链接") || err.contains("不存在"),
            "应说明悬空链接问题，实际: {}",
            err
        );
    }

    // ---------- 备份 ----------

    #[test]
    fn backup_copies_non_utf8_bytes() {
        // 关键：备份必须是字节级复制，非 UTF-8 内容也要能备份。
        setup_home("bak_nonutf8");
        let p = store::target_path().unwrap();
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let raw = [0x7b, 0xff, 0xfe, 0x7d];
        fs::write(&p, raw).unwrap();

        let dest = store::backup_file(&p).unwrap();
        let copied = fs::read(&dest).unwrap();
        assert_eq!(copied, raw, "备份应完整保留原始字节");
    }

    #[test]
    fn backup_of_missing_file_fails_cleanly() {
        setup_home("bak_missing");
        let p = store::target_path().unwrap();
        assert!(store::backup_file(&p).is_err(), "源文件不存在时备份应报错");
    }

    #[test]
    fn failed_write_cleans_up_temp_file() {
        // 写入失败路径不应留下临时文件垃圾。
        let base = setup_home("cleanup");
        let p = store::target_path().unwrap();
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        // 造一个不可写目录会让 rename 失败；这里用更稳妥的方式：
        // 先让目标父目录只读。
        let dir = p.parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let result = atomic_write("{\"x\":1}", false);
        // 恢复权限，避免影响后续测试
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = result;
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "失败后不应残留临时文件，实际: {:?}", leftovers);
        let _ = base;
    }
}
