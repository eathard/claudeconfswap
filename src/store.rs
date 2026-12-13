use anyhow::{Context, Result};
use chrono::Local;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::model::AppState;

/// 用户 home 目录。
///
/// 生产环境走 `dirs::home_dir()`（Linux/macOS 读 `$HOME`，Windows 走
/// `SHGetKnownFolderPath`）。测试环境下必须由 `TestHome` 覆盖，
/// 否则 Windows 上无法隔离——`SHGetKnownFolderPath` 不读环境变量，
/// 测试会直接改写用户真实的 `~/.claude/settings.json`。
///
/// 测试构建里如果 override 缺失，说明有测试漏了 `TestHome`；
/// 这时**直接 panic 而不是回退到真实 home**——回退会静默改写用户配置，
/// 曾经真的这样把一份真实 settings.json 写坏过。
pub fn home_dir() -> Result<PathBuf> {
    // 两个分支都写成块，cfg 只会保留其中一个，剩下的正好是函数尾表达式。
    #[cfg(test)]
    {
        Ok(crate::testutil::home_override().expect(
            "测试中必须先创建 TestHome 再访问 home 目录，\
             否则会改写用户真实配置（TestHome 持有串行锁并指向临时目录）",
        ))
    }
    #[cfg(not(test))]
    {
        dirs::home_dir().context("无法确定用户 home 目录")
    }
}

/// claudeconfswap 自己的数据目录：~/.claude/claudeconfswap/
pub fn data_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(".claude").join("claudeconfswap"))
}

pub fn presets_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("presets.json"))
}

pub fn backup_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("backups"))
}

/// 目标配置文件：~/.claude/settings.json
pub fn target_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".claude").join("settings.json"))
}

pub fn ensure_dirs() -> Result<()> {
    fs::create_dir_all(data_dir()?)?;
    fs::create_dir_all(backup_dir()?)?;
    Ok(())
}

/// 读取预设状态；不存在则写入默认状态并返回。仅测试使用，
/// 生产代码请用 `load_state_with_report` 以获知被跳过的条数。
#[cfg(test)]
pub fn load_state() -> Result<AppState> {
    load_state_with_report().map(|(state, _)| state)
}

/// 同 `load_state`，额外返回被丢弃的预设条数。
pub fn load_state_with_report() -> Result<(AppState, usize)> {
    ensure_dirs()?;
    let path = presets_path()?;
    if !path.exists() {
        let state = AppState::default();
        save_state(&state)?;
        return Ok((state, 0));
    }
    let text = fs::read_to_string(&path)
        .with_context(|| format!("读取 {} 失败", path.display()))?;

    // 整体解析成功：最常见路径。
    // 但整体成功不代表数据干净——重复 id 仍然存在，会让选择/删除指向错误对象。
    match serde_json::from_str::<AppState>(&text) {
        Ok(mut state) => {
            let dropped = dedup_presets(&mut state.presets);
            if dropped > 0 {
                eprintln!("presets.json 有 {} 条重复 id 的预设已被去重。", dropped);
                let _ = save_state(&state);
            }
            Ok((state, dropped))
        }
        Err(whole_err) => {
            // 逐条抢救：只丢弃真正畸形的那几条。
            if let Some((state, dropped)) = salvage_state(&text) {
                if dropped > 0 {
                    eprintln!(
                        "presets.json 有 {} 条预设格式错误已被跳过（其余已保留）。原始错误：{}",
                        dropped, whole_err
                    );
                }
                // 把抢救结果写回，避免下次启动重复解析坏数据。
                let _ = save_state(&state);
                return Ok((state, dropped));
            }

            // 连基本结构都无法识别：保留坏文件，回退默认。
            let stamp = Local::now().format("%Y%m%d-%H%M%S");
            let broken = path.with_extension(format!("json.corrupt-{}", stamp));
            let _ = fs::rename(&path, &broken);
            eprintln!(
                "presets.json 无法解析（{}），已保留为 {}，回退到默认预设。",
                whole_err,
                broken.display()
            );
            let state = AppState::default();
            save_state(&state)?;
            Ok((state, 0))
        }
    }
}

/// 去除重复 id 的预设，返回被移除的条数。保留先出现的那条。
fn dedup_presets(presets: &mut Vec<crate::model::Preset>) -> usize {
    let mut seen = std::collections::HashSet::new();
    let before = presets.len();
    presets.retain(|p| seen.insert(p.id.clone()));
    before - presets.len()
}

/// 逐条解析 presets 数组，保留合法条目。
///
/// 返回 None 表示连数组结构都取不到，调用方应回退到默认状态。
fn salvage_state(text: &str) -> Option<(AppState, usize)> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    let arr = root.get("presets")?.as_array()?;

    let mut presets = Vec::new();
    let mut dropped = 0usize;
    let mut seen_ids = std::collections::HashSet::new();
    for item in arr {
        match serde_json::from_value::<crate::model::Preset>(item.clone()) {
            // id 重复会让选择/删除逻辑指向错误对象，同样丢弃。
            Ok(p) if seen_ids.insert(p.id.clone()) => presets.push(p),
            _ => dropped += 1,
        }
    }

    let get_str = |k: &str| root.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    let state = AppState {
        target_path_display: get_str("target_path_display")
            .unwrap_or_else(|| "~/.claude/settings.json".into()),
        selected_id: get_str("selected_id"),
        active_id: get_str("active_id"),
        active_name: get_str("active_name"),
        presets,
    };
    Some((state, dropped))
}

pub fn save_state(state: &AppState) -> Result<()> {
    ensure_dirs()?;
    let path = presets_path()?;
    let text = serde_json::to_string_pretty(state)?;
    // 先写临时文件再 rename，避免写一半崩溃导致 presets.json 损坏。
    let tmp = path.with_extension(format!("json.ccs-{}.tmp", std::process::id()));
    fs::write(&tmp, &text).with_context(|| format!("写入 {} 失败", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("替换 {} 失败", path.display()));
    }
    Ok(())
}

/// 备份一个文件，返回备份文件路径。文件名带本地时间戳。
///
/// 使用字节级复制，因此非 UTF-8 内容也能正确备份。
pub fn backup_file(src: &Path) -> Result<PathBuf> {
    ensure_dirs()?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "settings.json".into());
    let dir = backup_dir()?;
    let mut dest = dir.join(format!("{}.{}.bak", name, stamp));
    // 同一秒内多次备份时加序号避免覆盖
    let mut n = 1;
    while dest.exists() {
        dest = dir.join(format!("{}.{}-{}.bak", name, stamp, n));
        n += 1;
    }
    fs::copy(src, &dest).with_context(|| format!("备份 {} 失败", src.display()))?;
    Ok(dest)
}

#[derive(Clone, Debug)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub name: String,
    pub modified: SystemTime,
}

/// 列出所有备份，按修改时间倒序（最新在前）。
///
/// 按 mtime 排序而非文件名：同秒内多次备份会带序号，
/// 字符串排序会把无序号那份排在最前，导致回滚拿到错误版本。
pub fn list_backups() -> Result<Vec<BackupInfo>> {
    let dir = backup_dir()?;
    let mut items = Vec::new();
    if !dir.exists() {
        return Ok(items);
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .map(|e| e == "bak")
                .unwrap_or(false)
        {
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            items.push(BackupInfo {
                name: path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
                path,
                modified,
            });
        }
    }
    // mtime 降序；mtime 相同（同一瞬间）时用文件名降序做稳定兜底。
    items.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.name.cmp(&a.name)));
    Ok(items)
}

pub fn count_backups() -> usize {
    list_backups().map(|v| v.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestHome;

    /// 每个测试独占一个临时 home（同时持有串行锁，避免并行互相污染）。
    fn setup_home(name: &str) -> TestHome {
        TestHome::new(name)
    }

    #[test]
    fn state_roundtrip() {
        let _home = setup_home("roundtrip");
        let state = AppState {
            selected_id: Some("p2".into()),
            ..Default::default()
        };
        save_state(&state).unwrap();
        let loaded = load_state().unwrap();
        assert_eq!(loaded.selected_id, Some("p2".into()));
        assert_eq!(loaded.presets.len(), 4);
        assert!(presets_path().unwrap().exists());
    }

    #[test]
    fn save_state_leaves_no_temp_file() {
        let _home = setup_home("no_tmp");
        save_state(&AppState::default()).unwrap();
        let dir = data_dir().unwrap();
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件，实际: {:?}", leftovers);
    }

    #[test]
    fn corrupt_presets_falls_back_and_preserves_broken_file() {
        // 关键：presets.json 损坏时程序仍要能启动，且坏文件不能被静默覆盖。
        let _home = setup_home("corrupt");
        ensure_dirs().unwrap();
        let p = presets_path().unwrap();
        fs::write(&p, "{ this is not valid json").unwrap();

        let state = load_state().expect("损坏时应回退到默认状态而非报错");
        assert_eq!(state.presets.len(), 4, "应回退到默认预设");

        // 坏文件应被改名保留
        let dir = data_dir().unwrap();
        let preserved: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("corrupt"))
            .collect();
        assert_eq!(preserved.len(), 1, "损坏文件应被保留，实际: {:?}", preserved);
    }

    // ---------- 畸形数据抢救（presets.json 是用户可手工编辑的文件） ----------

    #[test]
    fn single_malformed_preset_does_not_wipe_all_presets() {
        // 关键：一条预设写错不能导致用户全部预设丢失。
        let _home = setup_home("salvage");
        ensure_dirs().unwrap();
        let json = r#"{
  "target_path_display": "~/.claude/settings.json",
  "selected_id": "p1",
  "active_id": null,
  "active_name": null,
  "presets": [
    {"id":"p1","name":"重要预设A","desc":"d","abbr":"A","color":[1,2,3],"content":"{}"},
    {"id":"p2","name":"重要预设B","desc":"d","abbr":"B","color":[1,2,3],"content":"{}"},
    {"id":"p3","name":"重要预设C","desc":"d","abbr":"C","color":[1,2,3],"content":"{}"},
    {"id":"p4","name":"手滑写错color","desc":"d","abbr":"D","color":[1,2],"content":"{}"}
  ]
}"#;
        fs::write(presets_path().unwrap(), json).unwrap();

        let (state, dropped) = load_state_with_report().unwrap();
        assert_eq!(state.presets.len(), 3, "3 条正常预设必须保留");
        assert_eq!(dropped, 1, "应报告跳过了 1 条");
        let names: Vec<&str> = state.presets.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"重要预设A"));
        assert!(names.contains(&"重要预设C"));
        assert!(!names.contains(&"手滑写错color"), "畸形条目应被丢弃");
    }

    #[test]
    fn salvage_preserves_selected_and_active_ids() {
        let _home = setup_home("salvage_ids");
        ensure_dirs().unwrap();
        let json = r#"{
  "target_path_display": "/custom/path",
  "selected_id": "p2",
  "active_id": "p2",
  "active_name": "B",
  "presets": [
    {"id":"p1","name":"A","desc":"d","abbr":"A","color":[1,2,3],"content":"{}"},
    {"id":"p2","name":"B","desc":"d","abbr":"B","color":[1,2,3],"content":"{}"},
    {"id":"p3","name":"坏的","desc":"d","abbr":"C","color":"notarray","content":"{}"}
  ]
}"#;
        fs::write(presets_path().unwrap(), json).unwrap();

        let (state, _) = load_state_with_report().unwrap();
        assert_eq!(state.selected_id.as_deref(), Some("p2"));
        assert_eq!(state.active_id.as_deref(), Some("p2"));
        assert_eq!(state.active_name.as_deref(), Some("B"));
        assert_eq!(state.target_path_display, "/custom/path");
    }

    #[test]
    fn duplicate_preset_ids_are_deduplicated() {
        // id 重复会让选择/删除指向错误对象，必须去重。
        let _home = setup_home("salvage_dup");
        ensure_dirs().unwrap();
        let json = r#"{
  "target_path_display": "x",
  "selected_id": null,
  "active_id": null,
  "active_name": null,
  "presets": [
    {"id":"same","name":"第一个","desc":"d","abbr":"A","color":[1,2,3],"content":"{}"},
    {"id":"same","name":"重复id","desc":"d","abbr":"B","color":[1,2,3],"content":"{}"}
  ]
}"#;
        fs::write(presets_path().unwrap(), json).unwrap();

        let (state, dropped) = load_state_with_report().unwrap();
        assert_eq!(state.presets.len(), 1, "重复 id 应只保留一条");
        assert_eq!(dropped, 1);
        assert_eq!(state.presets[0].name, "第一个", "应保留先出现的");
    }

    #[test]
    fn missing_optional_fields_fall_back_to_defaults() {
        let _home = setup_home("salvage_missing");
        ensure_dirs().unwrap();
        // 顶层缺少 selected_id 等字段，但 presets 数组完整
        let json = r#"{"presets":[
  {"id":"p1","name":"A","desc":"d","abbr":"A","color":[1,2,3],"content":"{}"}
]}"#;
        fs::write(presets_path().unwrap(), json).unwrap();

        let (state, dropped) = load_state_with_report().unwrap();
        assert_eq!(state.presets.len(), 1);
        assert_eq!(dropped, 0);
        assert!(state.selected_id.is_none());
        assert_eq!(state.target_path_display, "~/.claude/settings.json");
    }

    #[test]
    fn all_presets_malformed_yields_empty_but_valid_state() {
        let _home = setup_home("salvage_all_bad");
        ensure_dirs().unwrap();
        let json = r#"{"presets":[
  {"id":"p1","name":"A","color":[1,2]},
  {"id":"p2","name":"B","color":[]}
]}"#;
        fs::write(presets_path().unwrap(), json).unwrap();

        let (state, dropped) = load_state_with_report().unwrap();
        assert!(state.presets.is_empty(), "全部畸形时应得到空列表");
        assert_eq!(dropped, 2);
        // 不应 panic，程序仍可正常操作
        assert!(state.selected_id.is_none());
    }

    #[test]
    fn presets_not_array_falls_back_to_default() {
        // 连数组结构都没有：无法抢救，回退默认并保留坏文件。
        let _home = setup_home("salvage_notarray");
        ensure_dirs().unwrap();
        fs::write(presets_path().unwrap(), r#"{"presets":"这不是数组"}"#).unwrap();

        let (state, _) = load_state_with_report().unwrap();
        assert_eq!(state.presets.len(), 4, "应回退到默认预设");

        let dir = data_dir().unwrap();
        let preserved: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("corrupt"))
            .collect();
        assert_eq!(preserved.len(), 1, "坏文件应被保留");
    }

    #[test]
    fn salvage_result_is_written_back() {
        // 抢救后的结果应落盘，避免下次启动重复解析坏数据。
        let _home = setup_home("salvage_persist");
        ensure_dirs().unwrap();
        let json = r#"{"presets":[
  {"id":"p1","name":"好预设","desc":"d","abbr":"A","color":[1,2,3],"content":"{}"},
  {"id":"p2","name":"坏的","desc":"d","abbr":"B","color":[1],"content":"{}"}
]}"#;
        fs::write(presets_path().unwrap(), json).unwrap();

        let _ = load_state_with_report().unwrap();

        // 第二次加载应能整体解析成功（已无坏数据）
        let (state2, dropped2) = load_state_with_report().unwrap();
        assert_eq!(dropped2, 0, "坏数据应已被清理");
        assert_eq!(state2.presets.len(), 1);
    }

    #[test]
    fn deeply_nested_presets_json_is_rejected_safely() {
        // serde 有 128 层递归保护，深层嵌套应报错而非栈溢出。
        let _home = setup_home("deep_nest");
        ensure_dirs().unwrap();
        let deep = format!("{}{}", "[".repeat(500), "]".repeat(500));
        fs::write(presets_path().unwrap(), &deep).unwrap();

        // 不应 panic
        let (state, _) = load_state_with_report().unwrap();
        assert_eq!(state.presets.len(), 4, "应回退默认");
    }

    #[test]
    fn empty_presets_file_falls_back_to_default() {
        let _home = setup_home("empty_file");
        ensure_dirs().unwrap();
        fs::write(presets_path().unwrap(), "").unwrap();
        let (state, _) = load_state_with_report().unwrap();
        assert_eq!(state.presets.len(), 4);
    }

    #[test]
    fn valid_state_reports_zero_dropped() {
        let _home = setup_home("no_drop");
        let (_, dropped) = load_state_with_report().unwrap();
        assert_eq!(dropped, 0, "正常状态不应报告丢弃");
    }

    #[test]
    fn backup_list_sorted_by_mtime_newest_first() {
        // 关键：同秒多次备份文件名排序会出错，必须按 mtime 排序。
        let _home = setup_home("sort");
        ensure_dirs().unwrap();
        let dir = backup_dir().unwrap();

        let names = [
            "settings.json.20251213-173000.bak",
            "settings.json.20251213-173000-1.bak",
            "settings.json.20251213-173000-2.bak",
        ];
        // 依次创建，mtime 递增；最后创建的才是真正最新
        for (i, n) in names.iter().enumerate() {
            fs::write(dir.join(n), format!("v{}", i)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let list = list_backups().unwrap();
        assert_eq!(list.len(), 3);
        assert!(
            list[0].name.ends_with("-2.bak"),
            "最新应是最后创建的那份，实际: {}",
            list[0].name
        );
    }

    #[test]
    fn backup_list_ignores_non_bak_files() {
        let _home = setup_home("filter");
        ensure_dirs().unwrap();
        let dir = backup_dir().unwrap();
        fs::write(dir.join("a.bak"), "x").unwrap();
        fs::write(dir.join("b.txt"), "x").unwrap();
        fs::write(dir.join("c.json"), "x").unwrap();
        assert_eq!(list_backups().unwrap().len(), 1);
    }

    #[test]
    fn backup_same_second_does_not_overwrite() {
        let _home = setup_home("same_sec");
        ensure_dirs().unwrap();
        let src = data_dir().unwrap().join("src.json");
        fs::write(&src, "content").unwrap();

        let a = backup_file(&src).unwrap();
        let b = backup_file(&src).unwrap();
        assert_ne!(a, b, "同秒两次备份不应互相覆盖");
        assert!(a.exists() && b.exists());
    }
}
