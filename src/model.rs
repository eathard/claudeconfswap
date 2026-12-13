use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// 进程内自增序号，配合时间戳保证预设 id 唯一。
static ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// 一份配置预设：名称、描述、配置内容快照。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub desc: String,
    pub abbr: String,
    pub color: [u8; 3],
    pub content: String,
}

impl Preset {
    pub fn new(name: String, content: String, palette_index: usize) -> Self {
        let palettes: [[u8; 3]; 6] = [
            [9, 105, 218],   // 蓝
            [130, 80, 223],  // 紫
            [217, 119, 87],  // 珊瑚
            [26, 127, 55],   // 绿
            [191, 135, 0],   // 琥珀
            [207, 34, 46],   // 红
        ];
        let abbr: String = name.chars().take(2).collect::<String>().to_uppercase();
        Self {
            // 时间戳 + 进程内序号，避免同一毫秒创建两个预设时 id 冲突。
            id: format!(
                "p{}-{}",
                chrono::Utc::now().timestamp_millis(),
                ID_SEQ.fetch_add(1, Ordering::Relaxed)
            ),
            name,
            desc: String::from("自定义配置"),
            abbr,
            color: palettes[palette_index % palettes.len()],
            content,
        }
    }
}

/// 应用状态，整体序列化到 presets.json。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppState {
    pub target_path_display: String,
    pub selected_id: Option<String>,
    pub active_id: Option<String>,
    pub presets: Vec<Preset>,
    pub active_name: Option<String>,
}

impl Default for AppState {
    fn default() -> Self {
        let presets = vec![
            Preset {
                id: "p1".into(),
                name: "日常开发".into(),
                desc: "常用权限与模型配置".into(),
                abbr: "DEV".into(),
                color: [9, 105, 218],
                content: "{\n  \"model\": \"claude-sonnet-4-20250514\",\n  \"theme\": \"dark\",\n  \"permissions\": {\n    \"allow\": [\"Read\", \"Edit\", \"Bash(npm run *)\", \"Bash(git status)\"],\n    \"deny\": [\"Bash(rm -rf *)\"]\n  },\n  \"env\": {\n    \"CLAUDE_CODE_MAX_OUTPUT_TOKENS\": \"8192\"\n  }\n}".into(),
            },
            Preset {
                id: "p2".into(),
                name: "只读审查".into(),
                desc: "禁止写入与命令，仅查看".into(),
                abbr: "RO".into(),
                color: [130, 80, 223],
                content: "{\n  \"model\": \"claude-sonnet-4-20250514\",\n  \"permissions\": {\n    \"allow\": [\"Read\", \"Grep\", \"Glob\"],\n    \"deny\": [\"Edit\", \"Write\", \"Bash(*)\"]\n  },\n  \"env\": {\n    \"DISABLE_AUTOUPDATER\": \"1\"\n  }\n}".into(),
            },
            Preset {
                id: "p3".into(),
                name: "调试模式".into(),
                desc: "开启 verbose 与调试日志".into(),
                abbr: "DBG".into(),
                color: [217, 119, 87],
                content: "{\n  \"model\": \"claude-opus-4-20250514\",\n  \"verbose\": true,\n  \"permissions\": {\n    \"allow\": [\"Bash(*)\"]\n  },\n  \"env\": {\n    \"ANTHROPIC_LOG\": \"debug\",\n    \"CLAUDE_CODE_MAX_OUTPUT_TOKENS\": \"16384\"\n  }\n}".into(),
            },
            Preset {
                id: "p4".into(),
                name: "极简配置".into(),
                desc: "只保留模型设置".into(),
                abbr: "MIN".into(),
                color: [26, 127, 55],
                content: "{\n  \"model\": \"claude-sonnet-4-20250514\"\n}".into(),
            },
        ];
        Self {
            target_path_display: String::from("~/.claude/settings.json"),
            selected_id: Some("p1".into()),
            active_id: Some("p1".into()),
            active_name: Some("日常开发".into()),
            presets,
        }
    }
}
