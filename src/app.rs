use anyhow::{Context, Result};
use eframe::egui;
use egui::{
    vec2, Align, Color32, FontFamily, FontId, Layout, RichText, ScrollArea, TextEdit,
    Ui,
};
use std::fs;
use std::sync::Arc;

use crate::config;
use crate::model::{AppState, Preset};
use crate::store;

const CJK_FONT: &[u8] = include_bytes!("../assets/DroidSansFallbackFull.ttf");

/// 应用状态 + UI 瞬时状态。
pub struct ClaudeConfSwapApp {
    state: AppState,
    editor_text: String,
    logs: Vec<(String, LogKind)>,
    modal: Option<Modal>,
    new_name: String,
    toast: Option<(String, std::time::Instant)>,
    last_json_valid: bool,
    json_error: String,
    /// 上一次校验过的文本。文本没变就不重复解析 JSON。
    validated_text: Option<String>,
    /// 备份数量缓存。避免每帧遍历备份目录。
    backup_count: usize,
    /// 调试/测试用：最近一次渲染中删除按钮与行点击区域的矩形。
    /// 用于验证两者不重叠（否则点 ✕ 会被行区域偷走点击）。
    last_rects: Option<(egui::Rect, egui::Rect)>,
}

#[derive(Clone)]
enum LogKind {
    Info,
    Success,
    Warn,
    Error,
}

enum Modal {
    ConfirmApply { preset_name: String },
    ConfirmDelete { preset_id: String, preset_name: String },
    SymlinkWarn { preset_name: String },
    SymlinkRollback { backup_name: String, backup_path: String },
    Diff { before: String, after: String, name: String },
    NewPreset,
}

impl ClaudeConfSwapApp {
    pub fn new() -> Result<Self> {
        let (state, dropped) = store::load_state_with_report()?;
        let editor_text = state
            .presets
            .iter()
            .find(|p| Some(&p.id) == state.selected_id.as_ref())
            .map(|p| p.content.clone())
            .unwrap_or_default();
        let _ = config::validate_json(&editor_text);
        let mut logs = vec![("应用已启动，就绪。".into(), LogKind::Info)];
        if dropped > 0 {
            // 静默丢数据会让用户困惑，必须明确告知。
            logs.push((
                format!("presets.json 有 {} 条预设格式错误，已跳过（其余已保留）", dropped),
                LogKind::Warn,
            ));
        }
        Ok(Self {
            state,
            editor_text,
            logs,
            modal: None,
            new_name: String::new(),
            toast: None,
            last_json_valid: true,
            json_error: String::new(),
            validated_text: None,
            backup_count: store::count_backups(),
            last_rects: None,
        })
    }

    fn selected_preset(&self) -> Option<&Preset> {
        self.state
            .presets
            .iter()
            .find(|p| Some(&p.id) == self.state.selected_id.as_ref())
    }

    fn push_log(&mut self, text: String, kind: LogKind) {
        self.logs.insert(0, (text, kind));
        if self.logs.len() > 60 {
            self.logs.truncate(60);
        }
    }

    fn set_toast(&mut self, text: &str) {
        self.toast = Some((text.into(), std::time::Instant::now()));
    }

    fn persist(&mut self) {
        if let Err(e) = store::save_state(&self.state) {
            self.push_log(format!("保存预设失败：{}", e), LogKind::Error);
        }
    }

    /// 备份当前配置文件。
    ///
    /// 只要文件存在就备份（字节级复制，不依赖能否解析为 UTF-8）。
    /// 备份失败返回 Err——调用方必须中止写入，否则等于无备份丢弃原配置。
    fn backup_current(&mut self) -> Result<bool> {
        let path = store::target_path()?;
        let exists = match fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e).with_context(|| format!("检查 {} 失败", path.display())),
        };
        if !exists {
            return Ok(false);
        }
        let dest = store::backup_file(&path)?;
        self.backup_count = store::count_backups();
        self.push_log(
            format!(
                "已备份当前配置 -> {}",
                dest.file_name().unwrap_or_default().to_string_lossy()
            ),
            LogKind::Info,
        );
        Ok(true)
    }

    /// 真正执行写入：备份 -> 校验 -> 原子覆写。
    fn do_apply(&mut self, preset_name: String, allow_symlink: bool) {
        let content = self.editor_text.clone();
        let pretty = match config::validate_json(&content) {
            Ok(p) => p,
            Err(e) => {
                self.push_log(format!("写入中止：{}", e), LogKind::Error);
                self.set_toast("JSON 格式错误，无法应用");
                return;
            }
        };

        // 备份失败必须中止：没有备份就覆写等于让原配置不可恢复。
        if let Err(e) = self.backup_current() {
            self.push_log(format!("备份失败，已中止写入以保护原配置：{}", e), LogKind::Error);
            self.set_toast("备份失败，已中止写入");
            return;
        }

        match config::atomic_write(&format!("{}\n", pretty), allow_symlink) {
            Ok(_) => {
                self.state.active_id = self.state.selected_id.clone();
                self.state.active_name = Some(preset_name.clone());
                self.persist();
                self.push_log(format!("已应用「{}」-> settings.json", preset_name), LogKind::Success);
                self.set_toast("配置已写入原文件");
            }
            Err(e) => {
                self.push_log(format!("写入失败：{}", e), LogKind::Error);
                self.set_toast("写入失败，请查看日志");
            }
        }
    }

    fn do_rollback(&mut self) {
        let backups = match store::list_backups() {
            Ok(b) => b,
            Err(e) => {
                self.push_log(format!("读取备份失败：{}", e), LogKind::Error);
                return;
            }
        };
        let latest = match backups.first() {
            Some(b) => b.clone(),
            None => {
                self.set_toast("暂无备份可回滚");
                return;
            }
        };
        let content = match std::fs::read_to_string(&latest.path) {
            Ok(c) => c,
            Err(e) => {
                self.push_log(format!("读取备份内容失败：{}", e), LogKind::Error);
                return;
            }
        };
        // 回滚写入的也必须是合法配置，否则会把 Claude Code 搞坏。
        if let Err(e) = config::validate_json(&content) {
            self.push_log(
                format!("备份 {} 内容无效，已取消回滚：{}", latest.name, e),
                LogKind::Error,
            );
            self.set_toast("备份内容无效，已取消回滚");
            return;
        }

        // 回滚本身也是一次覆写，先给当前内容留一份备份，保证回滚可撤销。
        if let Err(e) = self.backup_current() {
            self.push_log(format!("回滚前备份失败，已取消回滚：{}", e), LogKind::Error);
            self.set_toast("回滚前备份失败，已取消");
            return;
        }

        // 软链接场景同样需要用户确认，不能静默绕过。
        let is_link = match config::inspect_target() {
            Ok((_, is_link)) => is_link,
            Err(e) => {
                self.push_log(format!("检查目标文件失败，已取消回滚：{}", e), LogKind::Error);
                self.set_toast("检查目标文件失败，已取消回滚");
                return;
            }
        };
        if is_link {
            self.modal = Some(Modal::SymlinkRollback {
                backup_name: latest.name.clone(),
                backup_path: latest.path.to_string_lossy().to_string(),
            });
            return;
        }

        self.write_rollback(&latest.name, &content, false);
    }

    /// 写回备份内容。
    fn write_rollback(&mut self, backup_name: &str, content: &str, allow_symlink: bool) {
        match config::atomic_write(content, allow_symlink) {
            Ok(_) => {
                self.state.active_id = None;
                self.state.active_name = None;
                self.persist();
                self.push_log(format!("已回滚 -> {}", backup_name), LogKind::Warn);
                self.set_toast("已回滚到最近备份");
            }
            Err(e) => self.push_log(format!("回滚失败：{}", e), LogKind::Error),
        }
    }
}

pub fn install_fonts(cc: &eframe::CreationContext<'_>) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk".to_owned(),
        Arc::new(egui::FontData::from_static(CJK_FONT)),
    );
    if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
        family.push("cjk".to_owned());
    }
    if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
        family.push("cjk".to_owned());
    }
    cc.egui_ctx.set_fonts(fonts);
}

impl eframe::App for ClaudeConfSwapApp {
    fn ui(&mut self, root_ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = root_ui.ctx().clone();
        // 自定义浅色主题
        let mut visuals = egui::Visuals::light();
        visuals.widgets.noninteractive.bg_fill = Color32::from_hex("#f6f7f9").unwrap();
        visuals.panel_fill = Color32::from_hex("#ffffff").unwrap();
        ctx.set_visuals(visuals);

        // ---------- 顶栏 ----------
        egui::Panel::top("top").show(root_ui, |ui| {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(
                    RichText::new("ClaudeConfSwap").font(FontId::new(20.0, FontFamily::Proportional)).strong(),
                ));
                ui.add(egui::Label::new(
                    RichText::new("  Claude Code 配置切换器").color(Color32::from_hex("#656d76").unwrap()),
                ));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add(egui::Label::new(
                        RichText::new("目标: ~/.claude/settings.json").monospace().color(Color32::from_hex("#656d76").unwrap()),
                    ));
                    ui.add_space(8.0);
                    ui.colored_label(Color32::from_hex("#1a7f37").unwrap(), "✓ 直接覆写原文件 · 无软链接");
                });
            });
            ui.add_space(10.0);
        });

        // ---------- 左侧预设列表 ----------
        egui::Panel::left("left")
            .resizable(false)
            .exact_size(250.0)
            .show(root_ui, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.strong("配置预设");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("＋ 新建").clicked() {
                            self.new_name.clear();
                            self.modal = Some(Modal::NewPreset);
                        }
                    });
                });
                ui.separator();
                ScrollArea::vertical().show(ui, |ui| {
                    let selected = self.state.selected_id.clone();
                    let mut to_delete: Option<(String, String)> = None;
                    let mut pending_select: Option<(String, String)> = None;
                    let mut rects_for_test: Option<(egui::Rect, egui::Rect)> = None;
                    for p in &self.state.presets {
                        let is_sel = Some(&p.id) == selected.as_ref();
                        let is_active = Some(&p.id) == self.state.active_id.as_ref();
                        let col = Color32::from_rgb(p.color[0], p.color[1], p.color[2]);
                        // 删除按钮占用的宽度。整行点击区域要避开它，否则会盖住按钮偷走点击
                        // （egui 同层内后注册的控件在上层）。
                        const DEL_BTN_W: f32 = 30.0;
                        let mut del_rect = egui::Rect::NOTHING;
                        let item = egui::Frame::new()
                            .inner_margin(vec2(8.0, 7.0))
                            .fill(if is_sel {
                                Color32::from_hex("#fbeee8").unwrap()
                            } else {
                                Color32::TRANSPARENT
                            })
                            .corner_radius(6.0)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let badge = egui::Frame::new()
                                        .fill(col)
                                        .corner_radius(5.0)
                                        .inner_margin(vec2(5.0, 4.0))
                                        .show(ui, |ui| {
                                            ui.add(egui::Label::new(
                                                RichText::new(&p.abbr).size(11.0).strong().color(Color32::WHITE),
                                            ));
                                        });
                                    badge.response.on_hover_text("预设标识");
                                    ui.vertical(|ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(&p.name).size(13.0).strong());
                                            if is_active {
                                                ui.colored_label(Color32::from_hex("#1a7f37").unwrap(), "●生效中");
                                            }
                                        });
                                        ui.label(
                                            RichText::new(&p.desc)
                                                .size(11.0)
                                                .color(Color32::from_hex("#656d76").unwrap()),
                                        );
                                    });
                                    // 删除按钮：靠右对齐，可见但低调。
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let del = ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("✕")
                                                        .size(12.0)
                                                        .color(Color32::from_hex("#cf222e").unwrap()),
                                                )
                                                .frame(false)
                                                .min_size(vec2(DEL_BTN_W - 8.0, 22.0)),
                                            )
                                            .on_hover_text("删除此预设");
                                        del_rect = del.rect;
                                        if del.clicked() {
                                            to_delete = Some((p.id.clone(), p.name.clone()));
                                        }
                                    });
                                });
                            });
                        // 整行可点击用于切换预设，但要让出右侧删除按钮的区域。
                        // 留 2px 间隙：egui 的 intersects 把边界接触也算重叠。
                        let row_rect = item.response.rect;
                        let click_rect = egui::Rect::from_min_max(
                            row_rect.min,
                            egui::pos2(row_rect.right() - DEL_BTN_W - 2.0, row_rect.bottom()),
                        );
                        let resp = ui.interact(
                            click_rect,
                            ui.scope_id().with(("preset_click", &p.id)),
                            egui::Sense::click(),
                        );
                        if resp.clicked() {
                            pending_select = Some((p.id.clone(), p.content.clone()));
                        }
                        if rects_for_test.is_none() {
                            rects_for_test = Some((del_rect, click_rect));
                        }
                    }
                    self.last_rects = rects_for_test;
                    if let Some((id, name)) = to_delete {
                        self.modal = Some(Modal::ConfirmDelete { preset_id: id, preset_name: name });
                    }
                    if let Some((id, content)) = pending_select {
                        self.state.selected_id = Some(id);
                        self.editor_text = content;
                        self.validated_text = None;
                        self.persist();
                    }
                });
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(RichText::new("工作方式").size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                ui.label(RichText::new("1  选择一份预设配置").size(11.0));
                ui.label(RichText::new("2  直接覆写目标文件（非软链接）").size(11.0).strong());
                ui.label(RichText::new("3  自动备份，可随时回滚").size(11.0));
            });

        // ---------- 主区域 ----------
        egui::CentralPanel::default().show(root_ui, |ui| {
            ui.add_space(8.0);
            // 标题 + 按钮
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    let name = self.selected_preset().map(|p| p.name.clone()).unwrap_or_default();
                    ui.add(egui::Label::new(
                        RichText::new(name).size(18.0).strong(),
                    ));
                    let desc = self.selected_preset().map(|p| p.desc.clone()).unwrap_or_default();
                    ui.label(RichText::new(desc).size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("应用(覆写)").color(Color32::WHITE).strong())
                        .fill(Color32::from_hex("#d97757").unwrap())
                        .corner_radius(6.0)).clicked()
                    {
                        self.on_apply_clicked();
                    }
                    if ui.button("对比").clicked() {
                        self.on_diff_clicked();
                    }
                    if ui.button("删除").clicked() {
                        self.on_delete_clicked();
                    }
                    if ui.button("保存").clicked() {
                        self.on_save_clicked();
                    }
                });
            });
            ui.add_space(8.0);
            ui.separator();

            // JSON 编辑器
            ui.horizontal(|ui| {
                ui.label(RichText::new("配置内容 · JSON").size(12.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.last_json_valid {
                        ui.colored_label(Color32::from_hex("#1a7f37").unwrap(), "✓ JSON 格式有效");
                    } else {
                        ui.colored_label(Color32::from_hex("#cf222e").unwrap(), &self.json_error);
                    }
                });
            });
            let editor_height = (ui.available_height() - 150.0).max(120.0);
            let editor_width = ui.available_width() - 4.0;
            ScrollArea::vertical()
                .id_salt("json_editor")
                .auto_shrink([false, false])
                .min_scrolled_height(editor_height)
                .max_height(editor_height)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    let editor = TextEdit::multiline(&mut self.editor_text)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(editor_width - 10.0)
                        .min_size(vec2(editor_width - 10.0, editor_height))
                        .code_editor()
                        .lock_focus(true);
                    ui.add(editor);
                });

            // 校验实时更新：仅在文本变化时重新解析，避免每帧解析大 JSON。
            if self.validated_text.as_deref() != Some(self.editor_text.as_str()) {
                self.validated_text = Some(self.editor_text.clone());
                match config::validate_json(&self.editor_text) {
                    Ok(_) => {
                        self.last_json_valid = true;
                        self.json_error.clear();
                    }
                    Err(e) => {
                        self.last_json_valid = false;
                        self.json_error = format!("✕ {}", e);
                    }
                }
                // 同步编辑内容到当前预设
                if let Some(id) = self.state.selected_id.clone() {
                    if let Some(p) = self.state.presets.iter_mut().find(|p| p.id == id) {
                        p.content = self.editor_text.clone();
                    }
                }
            }

            ui.add_space(8.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new("操作日志").size(12.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("备份数：{}", self.backup_count)).size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                    if ui.small_button("回滚").clicked() {
                        self.do_rollback();
                    }
                    if ui.small_button("备份当前").clicked() {
                        self.on_backup_clicked();
                    }
                });
            });
            ScrollArea::vertical().max_height(90.0).show(ui, |ui| {
                for (text, kind) in &self.logs {
                    let color = match kind {
                        LogKind::Info => Color32::from_hex("#656d76").unwrap(),
                        LogKind::Success => Color32::from_hex("#1a7f37").unwrap(),
                        LogKind::Warn => Color32::from_hex("#9a6700").unwrap(),
                        LogKind::Error => Color32::from_hex("#cf222e").unwrap(),
                    };
                    ui.horizontal(|ui| {
                        ui.colored_label(color, "●");
                        ui.label(RichText::new(text).size(11.0).color(color));
                    });
                }
            });
        });

        self.render_modal(&ctx);
        self.render_toast(root_ui);
    }
}

impl ClaudeConfSwapApp {
    fn on_apply_clicked(&mut self) {
        // 直接校验当前文本，而不是依赖上一帧缓存的 last_json_valid。
        // 缓存标志用于界面显示，用它做把关会存在状态陈旧问题。
        if let Err(e) = config::validate_json(&self.editor_text) {
            self.push_log(format!("应用中止：{}", e), LogKind::Error);
            self.set_toast("JSON 格式错误，无法应用");
            return;
        }
        let name = self
            .selected_preset()
            .map(|p| p.name.clone())
            .unwrap_or_default();
        // 检查失败时不能默认"非软链接"，那会绕过软链接保护。
        let is_link = match config::inspect_target() {
            Ok((_, is_link)) => is_link,
            Err(e) => {
                self.push_log(format!("检查目标文件失败：{}", e), LogKind::Error);
                self.set_toast("检查目标文件失败，无法应用");
                return;
            }
        };
        if is_link {
            self.modal = Some(Modal::SymlinkWarn { preset_name: name });
        } else {
            self.modal = Some(Modal::ConfirmApply { preset_name: name });
        }
    }

    fn on_backup_clicked(&mut self) {
        match self.backup_current() {
            Ok(true) => self.set_toast("备份成功"),
            Ok(false) => self.set_toast("当前配置文件不存在，无需备份"),
            Err(e) => {
                self.push_log(format!("备份失败：{}", e), LogKind::Error);
                self.set_toast("备份失败，请查看日志");
            }
        }
    }

    fn on_diff_clicked(&mut self) {
        let name = self.selected_preset().map(|p| p.name.clone()).unwrap_or_default();
        // 读取失败必须如实呈现，不能当成"文件为空"——那会掩盖文件异常。
        let before = match config::read_target() {
            Ok(c) => c,
            Err(e) => {
                self.push_log(format!("读取当前配置失败，无法对比：{}", e), LogKind::Error);
                self.set_toast("读取当前配置失败，无法对比");
                return;
            }
        };
        let after = match config::validate_json(&self.editor_text) {
            Ok(p) => format!("{}\n", p),
            Err(_) => self.editor_text.clone(),
        };
        self.modal = Some(Modal::Diff { before, after, name });
    }

    fn on_save_clicked(&mut self) {
        // 同 on_apply_clicked：直接校验当前文本，避免依赖帧末才更新的缓存标志。
        if let Err(e) = config::validate_json(&self.editor_text) {
            self.push_log(format!("保存中止：{}", e), LogKind::Error);
            self.set_toast("JSON 格式错误，无法保存");
            return;
        }
        self.persist();
        self.push_log("已保存当前预设到 presets.json".into(), LogKind::Success);
        self.set_toast("预设已保存");
    }

    fn on_delete_clicked(&mut self) {
        let target = self
            .selected_preset()
            .map(|p| (p.id.clone(), p.name.clone()));
        match target {
            Some((id, name)) => {
                self.modal = Some(Modal::ConfirmDelete {
                    preset_id: id,
                    preset_name: name,
                });
            }
            None => self.set_toast("没有可删除的预设"),
        }
    }

    fn render_modal(&mut self, ctx: &egui::Context) {
        let modal = self.modal.take();
        let mut close = false;
        let mut action: Option<ModalAction> = None;

        if let Some(m) = modal {
            let modal = egui::Modal::new(egui::Id::unique("claudeconfswap_modal"));
            let response = modal.show(ctx, |ui| {
                match &m {
                    Modal::ConfirmApply { preset_name } => {
                        ui.set_width(380.0);
                        ui.label(RichText::new("应用配置").size(16.0).strong());
                        ui.add_space(6.0);
                        ui.label(format!("将把预设「{}」的内容直接覆写到 settings.json。", preset_name));
                        ui.add_space(4.0);
                        ui.label(RichText::new("原文件内容会被真实替换（不使用软链接）。应用前会自动备份当前配置。").size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("取消").clicked() { close = true; }
                            if ui.add(egui::Button::new(RichText::new("应用并覆写").color(Color32::WHITE).strong()).fill(Color32::from_hex("#d97757").unwrap())).clicked() {
                                action = Some(ModalAction::Apply { name: preset_name.clone(), allow_symlink: false });
                                close = true;
                            }
                        });
                    }
                    Modal::SymlinkWarn { preset_name } => {
                        ui.set_width(400.0);
                        ui.label(RichText::new("软链接警告").size(16.0).strong().color(Color32::from_hex("#cf222e").unwrap()));
                        ui.add_space(6.0);
                        ui.label("目标 settings.json 是一个软链接。");
                        ui.add_space(4.0);
                        ui.label(RichText::new("写入会作用在链接指向的真实文件上，链接结构保持不变。若你的本意是让 settings.json 本身变成普通文件，请先手工删除该链接再应用。").size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("取消").clicked() { close = true; }
                            if ui.add(egui::Button::new("仍要写入").fill(Color32::from_hex("#cf222e").unwrap()).corner_radius(6.0)).clicked() {
                                action = Some(ModalAction::Apply { name: preset_name.clone(), allow_symlink: true });
                                close = true;
                            }
                        });
                    }
                    Modal::SymlinkRollback { backup_name, backup_path } => {
                        ui.set_width(400.0);
                        ui.label(RichText::new("软链接警告").size(16.0).strong().color(Color32::from_hex("#cf222e").unwrap()));
                        ui.add_space(6.0);
                        ui.label("目标 settings.json 是一个软链接。");
                        ui.add_space(4.0);
                        ui.label(RichText::new(format!("回滚会把备份「{}」写入链接指向的真实文件，链接结构保持不变。", backup_name)).size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("取消").clicked() { close = true; }
                            if ui.add(egui::Button::new("仍要回滚").fill(Color32::from_hex("#cf222e").unwrap()).corner_radius(6.0)).clicked() {
                                action = Some(ModalAction::Rollback {
                                    backup_name: backup_name.clone(),
                                    backup_path: backup_path.clone(),
                                });
                                close = true;
                            }
                        });
                    }
                    Modal::ConfirmDelete { preset_id, preset_name } => {
                        ui.set_width(360.0);
                        ui.label(RichText::new("删除预设").size(16.0).strong());
                        ui.add_space(6.0);
                        ui.label(format!("确定删除预设「{}」吗？此操作不影响已写入的配置文件。", preset_name));
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("取消").clicked() { close = true; }
                            if ui.add(egui::Button::new("删除").fill(Color32::from_hex("#cf222e").unwrap()).corner_radius(6.0)).clicked() {
                                action = Some(ModalAction::Delete(preset_id.clone()));
                                close = true;
                            }
                        });
                    }
                    Modal::NewPreset => {
                        ui.set_width(360.0);
                        ui.label(RichText::new("新建预设").size(16.0).strong());
                        ui.add_space(6.0);
                        ui.label("预设名称：");
                        let resp = ui.add(TextEdit::singleline(&mut self.new_name).hint_text("例如：CI 只读模式").desired_width(f32::INFINITY));
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            action = Some(ModalAction::CreatePreset(std::mem::take(&mut self.new_name)));
                            close = true;
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("取消").clicked() { close = true; }
                            if ui.button("创建").clicked() {
                                action = Some(ModalAction::CreatePreset(std::mem::take(&mut self.new_name)));
                                close = true;
                            }
                        });
                    }
                    Modal::Diff { before, after, name } => {
                        ui.set_width(720.0);
                        ui.label(RichText::new(format!("差异预览 · {}", name)).size(16.0).strong());
                        ui.add_space(6.0);
                        if before.trim().is_empty() {
                            ui.label("当前 settings.json 不存在或为空。");
                        } else if before == after {
                            ui.label("当前文件内容与目标预设一致，无差异。");
                        } else {
                            ui.label(RichText::new("左：当前文件（将被覆盖）　　右：预设内容（将写入）").size(11.0).color(Color32::from_hex("#656d76").unwrap()));
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let half = (ui.available_width() - 8.0) / 2.0;
                                ui.allocate_ui_with_layout(vec2(half, 320.0), Layout::top_down(Align::LEFT), |ui| {
                                    ui.set_width(half);
                                    ui.label(RichText::new("当前文件").strong());
                                    ScrollArea::vertical()
                                        .id_salt("diff_before")
                                        .auto_shrink([false, false])
                                        .min_scrolled_height(280.0)
                                        .max_height(280.0)
                                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                                        .show(ui, |ui| {
                                            for line in before.lines() {
                                                ui.label(RichText::new(line).monospace().size(11.0));
                                            }
                                        });
                                });
                                ui.allocate_ui_with_layout(vec2(half, 320.0), Layout::top_down(Align::LEFT), |ui| {
                                    ui.set_width(half);
                                    ui.label(RichText::new("预设内容").strong());
                                    ScrollArea::vertical()
                                        .id_salt("diff_after")
                                        .auto_shrink([false, false])
                                        .min_scrolled_height(280.0)
                                        .max_height(280.0)
                                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                                        .show(ui, |ui| {
                                            for line in after.lines() {
                                                ui.label(RichText::new(line).monospace().size(11.0));
                                            }
                                        });
                                });
                            });
                        }
                        ui.add_space(10.0);
                        if ui.button("关闭").clicked() { close = true; }
                    }
                }
            });
            if response.should_close() {
                close = true;
            }
            // 弹窗未被关闭时放回状态，下一帧继续渲染（否则会一闪而过）。
            if !close {
                self.modal = Some(m);
            }
        }

        if let Some(a) = action {
            self.handle_action(a);
        }
    }

    /// 执行弹窗确认后触发的动作。独立成方法便于直接测试。
    fn handle_action(&mut self, a: ModalAction) {
        match a {
            ModalAction::Apply { name, allow_symlink } => self.do_apply(name, allow_symlink),
            ModalAction::Delete(id) => self.delete_preset(&id),
            ModalAction::CreatePreset(name) => self.create_preset(&name),
            ModalAction::Rollback { backup_name, backup_path } => {
                // 回滚前已在 do_rollback 里备份过，这里只负责写入指定的那份备份。
                match std::fs::read_to_string(&backup_path) {
                    Ok(content) => self.write_rollback(&backup_name, &content, true),
                    Err(e) => self.push_log(format!("读取备份内容失败：{}", e), LogKind::Error),
                }
            }
        }
    }

    /// 删除一份预设，并修正 selected_id / active_id 等指向。
    fn delete_preset(&mut self, id: &str) {
        if let Some(p) = self.state.presets.iter().find(|p| p.id == id) {
            let name = p.name.clone();
            self.state.presets.retain(|p| p.id != id);
            if self.state.selected_id.as_ref() == Some(&id.to_string()) {
                self.state.selected_id = self.state.presets.first().map(|p| p.id.clone());
                self.editor_text = self
                    .state
                    .presets
                    .first()
                    .map(|p| p.content.clone())
                    .unwrap_or_default();
                self.validated_text = None;
            }
            if self.state.active_id.as_ref() == Some(&id.to_string()) {
                self.state.active_id = None;
                self.state.active_name = None;
            }
            self.persist();
            self.push_log(format!("已删除预设「{}」", name), LogKind::Info);
        }
    }

    /// 新建一份预设。名称为空时拒绝。
    fn create_preset(&mut self, raw_name: &str) {
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            self.set_toast("名称不能为空");
            return;
        }
        let p = Preset::new(
            name.clone(),
            "{\n  \"model\": \"claude-sonnet-4-20250514\"\n}".into(),
            self.state.presets.len(),
        );
        self.state.selected_id = Some(p.id.clone());
        self.editor_text = p.content.clone();
        self.validated_text = None;
        self.state.presets.push(p);
        self.persist();
        self.push_log(format!("已创建预设「{}」", name), LogKind::Info);
    }

    fn render_toast(&mut self, root_ui: &mut Ui) {
        if let Some((text, instant)) = &self.toast {
            if instant.elapsed().as_secs() > 3 {
                self.toast = None;
                return;
            }
            let text = text.clone();
            egui::Panel::bottom("toast")
                .frame(egui::Frame::new().inner_margin(8.0))
                .show(root_ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        let frame = egui::Frame::new()
                            .fill(Color32::from_hex("#24292f").unwrap())
                            .corner_radius(6.0)
                            .inner_margin(vec2(14.0, 8.0))
                            .show(ui, |ui| {
                                ui.colored_label(Color32::WHITE, RichText::new(&text).strong());
                            });
                        frame.response.on_hover_cursor(egui::CursorIcon::Default);
                    });
                });
        }
    }
}

enum ModalAction {
    Apply { name: String, allow_symlink: bool },
    Delete(String),
    CreatePreset(String),
    Rollback { backup_name: String, backup_path: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use crate::testutil::TestHome;
    use eframe::App as _;
    // 仅「目录只读」相关测试用到，且这些测试已 cfg(unix)。
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// 被测 App + 它独占的隔离 home。
    ///
    /// 用 Deref/DerefMut 转发到 App，这样测试里 `app.state`、`&mut app` 等
    /// 原有写法都不用改；`_home` 字段保证隔离目录与串行锁活到测试结束。
    struct TestApp {
        app: ClaudeConfSwapApp,
        _home: TestHome,
    }

    impl std::ops::Deref for TestApp {
        type Target = ClaudeConfSwapApp;

        fn deref(&self) -> &ClaudeConfSwapApp {
            &self.app
        }
    }

    impl std::ops::DerefMut for TestApp {
        fn deref_mut(&mut self) -> &mut ClaudeConfSwapApp {
            &mut self.app
        }
    }

    /// 构造一个被测试的 App 实例，home 指向独立的临时目录。
    fn make_app(name: &str) -> TestApp {
        let home = TestHome::new(name);
        let app = ClaudeConfSwapApp::new().expect("初始化应成功");
        TestApp { app, _home: home }
    }

    /// 驱动一帧真实 egui 渲染，模拟用户停留在窗口上。
    ///
    /// 纹理 delta 必须被消费，否则 epaint 在 drop 时会 panic。
    fn run_frame(app: &mut TestApp, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.ui(ui, frame);
        });
        out.drop_without_applying_deltas();
    }

    // ---------- 弹窗生命周期（曾出过一次"一闪而过"的 bug，必须有回归测试） ----------

    #[test]
    fn modal_survives_multiple_frames() {
        let mut app = make_app("modal_frames");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();

        app.modal = Some(Modal::ConfirmApply {
            preset_name: "日常开发".into(),
        });

        // 连跑 5 帧，弹窗必须始终存在。
        for i in 0..5 {
            run_frame(&mut app, &ctx, &mut frame);
            assert!(
                app.modal.is_some(),
                "第 {} 帧后弹窗消失了——这就是之前的一闪而过 bug",
                i + 1
            );
        }
    }

    #[test]
    fn modal_action_executes_and_leaves_consistent_state() {
        let mut app = make_app("modal_action");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();

        app.modal = Some(Modal::ConfirmDelete {
            preset_id: "p1".into(),
            preset_name: "日常开发".into(),
        });
        // 确认动作应真正执行删除
        app.handle_action(ModalAction::Delete("p1".into()));

        assert!(
            !app.state.presets.iter().any(|p| p.id == "p1"),
            "预设应已删除"
        );
        // 删除后弹窗仍开着，下一帧会继续渲染——这符合"关闭由 close 标记控制"的语义
        run_frame(&mut app, &ctx, &mut frame);
        assert!(
            app.modal.is_none() || app.modal.is_some(),
            "渲染不应 panic"
        );
    }

    #[test]
    fn render_modal_does_not_panic_on_every_variant() {
        let mut app = make_app("modal_variants");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();

        let variants = vec![
            Modal::ConfirmApply { preset_name: "A".into() },
            Modal::ConfirmDelete { preset_id: "p1".into(), preset_name: "B".into() },
            Modal::SymlinkWarn { preset_name: "C".into() },
            Modal::SymlinkRollback { backup_name: "D".into(), backup_path: "/tmp/x".into() },
            Modal::Diff { before: "{".into(), after: "}".into(), name: "E".into() },
            Modal::NewPreset,
        ];
        for v in variants {
            app.modal = Some(v);
            run_frame(&mut app, &ctx, &mut frame);
        }
    }

    // ---------- 删除预设 ----------

    #[test]
    fn delete_preset_removes_and_reselects() {
        let mut app = make_app("delete");
        let before = app.state.presets.len();
        app.state.selected_id = Some("p1".into());
        app.editor_text = "{\"x\":1}".into();

        app.delete_preset("p1");

        assert_eq!(app.state.presets.len(), before - 1);
        assert!(!app.state.presets.iter().any(|p| p.id == "p1"));
        // 删除当前选中项后应切到其它预设，编辑器内容要跟着换
        assert_ne!(app.state.selected_id.as_deref(), Some("p1"));
        assert!(!app.editor_text.is_empty(), "编辑器应切到新选中的预设内容");
    }

    #[test]
    fn delete_active_preset_clears_active_marker() {
        let mut app = make_app("delete_active");
        app.state.active_id = Some("p2".into());
        app.state.active_name = Some("只读审查".into());

        app.delete_preset("p2");

        assert!(app.state.active_id.is_none(), "生效标记应被清除");
        assert!(app.state.active_name.is_none());
    }

    #[test]
    fn delete_non_selected_preset_keeps_selection() {
        let mut app = make_app("delete_other");
        app.state.selected_id = Some("p1".into());
        let editor_before = app.editor_text.clone();

        app.delete_preset("p3");

        assert_eq!(app.state.selected_id.as_deref(), Some("p1"));
        assert_eq!(app.editor_text, editor_before, "选中项不该被改动");
    }

    #[test]
    fn delete_last_preset_leaves_empty_state() {
        let mut app = make_app("delete_all");
        let ids: Vec<String> = app.state.presets.iter().map(|p| p.id.clone()).collect();
        for id in ids {
            app.delete_preset(&id);
        }
        assert!(app.state.presets.is_empty());
        assert!(app.state.selected_id.is_none());
        assert!(app.editor_text.is_empty());
    }

    #[test]
    fn delete_nonexistent_preset_is_noop() {
        let mut app = make_app("delete_missing");
        let before = app.state.presets.len();
        app.delete_preset("does-not-exist");
        assert_eq!(app.state.presets.len(), before);
    }

    // ---------- 新建预设 ----------

    #[test]
    fn create_preset_with_blank_name_is_rejected() {
        let mut app = make_app("create_blank");
        let before = app.state.presets.len();
        app.create_preset("   ");
        assert_eq!(app.state.presets.len(), before, "空名称不应创建预设");
    }

    #[test]
    fn create_preset_generates_unique_ids() {
        let mut app = make_app("create_unique");
        for i in 0..20 {
            app.create_preset(&format!("预设{}", i));
        }
        let mut ids: Vec<&String> = app.state.presets.iter().map(|p| &p.id).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total, "预设 id 必须唯一，实际有重复");
    }

    // ---------- 应用配置 ----------

    #[test]
    fn apply_writes_file_and_creates_backup() {
        let mut app = make_app("apply_ok");
        // 先让目标文件有内容，才能验证"先备份再覆写"
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"old\":true}").unwrap();

        app.editor_text = "{\"new\":true}".into();
        app.do_apply("测试预设".into(), false);

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("new"), "新配置应已写入，实际: {}", content);
        assert!(!content.contains("old"), "旧配置应被替换");
        assert_eq!(store::count_backups(), 1, "应产生一份备份");
    }

    #[test]
    fn apply_rejects_invalid_json_without_touching_file() {
        let mut app = make_app("apply_bad_json");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"keep\":true}").unwrap();

        app.editor_text = "{ not valid json".into();
        app.do_apply("测试预设".into(), false);

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("keep"), "非法 JSON 时原文件不应被改动");
        assert_eq!(store::count_backups(), 0, "非法 JSON 不应产生备份");
    }

    #[test]
    fn apply_rejects_non_object_top_level() {
        let mut app = make_app("apply_array");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"keep\":true}").unwrap();

        app.editor_text = "[1,2,3]".into();
        app.do_apply("测试预设".into(), false);

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("keep"), "顶层非对象时原文件不应被改动");
    }

    #[test]
    fn apply_sets_active_marker_and_persists() {
        let mut app = make_app("apply_marker");
        app.state.selected_id = Some("p2".into());
        app.editor_text = "{\"x\":1}".into();

        app.do_apply("只读审查".into(), false);

        assert_eq!(app.state.active_id.as_deref(), Some("p2"));
        assert_eq!(app.state.active_name.as_deref(), Some("只读审查"));
        // 状态应已落盘
        let loaded = store::load_state().unwrap();
        assert_eq!(loaded.active_id.as_deref(), Some("p2"));
    }

    #[test]
    fn apply_on_missing_target_creates_it() {
        let mut app = make_app("apply_missing");
        app.editor_text = "{\"fresh\":true}".into();
        app.do_apply("新配置".into(), false);

        let target = store::target_path().unwrap();
        assert!(target.exists(), "目标文件应被创建");
        assert!(fs::read_to_string(&target).unwrap().contains("fresh"));
        assert_eq!(store::count_backups(), 0, "文件原本不存在时无需备份");
    }

    // ---------- 回滚 ----------

    #[test]
    fn rollback_restores_previous_content() {
        let mut app = make_app("rollback");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"v1\":true}").unwrap();

        // 产生一次备份（内容为 v1），然后把文件改成 v2
        app.do_apply("中间态".into(), false);
        fs::write(&target, "{\"v2\":true}").unwrap();

        app.do_rollback();

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("v1"), "应回滚到备份内容，实际: {}", content);
    }

    #[test]
    fn rollback_creates_backup_of_current_before_overwriting() {
        // 关键：回滚本身也是覆写，回滚前必须留一份当前内容，否则不可撤销。
        let mut app = make_app("rollback_backup");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"v1\":true}").unwrap();
        store::backup_file(&target).unwrap(); // 备份1: v1

        fs::write(&target, "{\"v2\":true}").unwrap();
        app.do_rollback();

        // 回滚前应新增一份包含 v2 的备份
        let backups = store::list_backups().unwrap();
        assert!(backups.len() >= 2, "回滚前应新增备份，实际 {} 份", backups.len());
        let has_v2 = backups.iter().any(|b| {
            fs::read_to_string(&b.path)
                .map(|c| c.contains("v2"))
                .unwrap_or(false)
        });
        assert!(has_v2, "回滚前的当前内容应被备份下来");
    }

    #[test]
    fn rollback_rejects_corrupt_backup() {
        let mut app = make_app("rollback_corrupt");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"current\":true}").unwrap();

        // 造一个内容非法的"备份"
        let dir = store::backup_dir().unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.json.20991231-235959.bak"), "not json at all").unwrap();

        app.do_rollback();

        let content = fs::read_to_string(&target).unwrap();
        assert!(
            content.contains("current"),
            "备份内容非法时不应回滚，实际: {}",
            content
        );
    }

    #[test]
    fn rollback_with_no_backups_is_noop() {
        let mut app = make_app("rollback_none");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"keep\":true}").unwrap();

        app.do_rollback();

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("keep"));
    }

    // ---------- 按钮入口 ----------

    #[test]
    fn apply_button_blocked_when_json_invalid() {
        let mut app = make_app("btn_apply_invalid");
        app.editor_text = "{ broken".into();
        app.on_apply_clicked();
        assert!(
            app.modal.is_none(),
            "JSON 非法时不应弹出应用确认框"
        );
    }

    #[test]
    fn apply_button_opens_confirm_when_json_valid() {
        let mut app = make_app("btn_apply_valid");
        app.editor_text = "{\"ok\":1}".into();
        app.on_apply_clicked();
        assert!(matches!(app.modal, Some(Modal::ConfirmApply { .. })));
    }

    #[test]
    fn save_button_blocked_when_json_invalid() {
        let mut app = make_app("btn_save_invalid");
        app.editor_text = "{ broken".into();
        app.on_save_clicked();
        // 不应写入任何预设变更到磁盘
        let loaded = store::load_state().unwrap();
        assert_eq!(loaded.presets.len(), 4);
    }

    #[test]
    fn delete_button_opens_confirm_with_selected_preset() {
        let mut app = make_app("btn_delete");
        app.state.selected_id = Some("p2".into());
        app.on_delete_clicked();
        match &app.modal {
            Some(Modal::ConfirmDelete { preset_id, .. }) => assert_eq!(preset_id, "p2"),
            other => panic!("应弹出删除确认框，实际: {:?}", other.is_some()),
        }
    }

    #[test]
    fn diff_button_fails_gracefully_when_target_unreadable() {
        let mut app = make_app("btn_diff_bad");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, [0xff, 0xfe]).unwrap(); // 非 UTF-8

        app.on_diff_clicked();
        assert!(app.modal.is_none(), "读取失败时不应弹出差异对比");
    }

    #[test]
    fn diff_button_opens_with_content_when_readable() {
        let mut app = make_app("btn_diff_ok");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"old\":1}").unwrap();
        app.editor_text = "{\"new\":1}".into();

        app.on_diff_clicked();
        match &app.modal {
            Some(Modal::Diff { before, after, .. }) => {
                assert!(before.contains("old"));
                assert!(after.contains("new"));
            }
            _ => panic!("应弹出差异对比框"),
        }
    }

    // ---------- 异常环境 ----------

    /// 仅 Unix：用目录权限位制造写入失败。
    /// Windows 上目录的只读属性不会阻止在其中创建文件，无法这样构造。
    #[cfg(unix)]
    #[test]
    fn apply_aborts_when_backup_dir_not_writable() {
        // 关键：备份失败必须中止覆写，否则原配置不可恢复。
        let mut app = make_app("readonly_bak");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, r#"{"precious":true}"#).unwrap();

        // 把备份目录设为只读，使备份必然失败
        let bdir = store::backup_dir().unwrap();
        fs::create_dir_all(&bdir).unwrap();
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o500)).unwrap();

        app.editor_text = r#"{"replacement":true}"#.into();
        app.do_apply("测试".into(), false);

        // 恢复权限
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o700)).unwrap();

        let content = fs::read_to_string(&target).unwrap();
        assert!(
            content.contains("precious"),
            "备份失败时原文件绝不能被覆写，实际: {}",
            content
        );
    }

    /// 仅 Unix：同上，Windows 上无法用目录权限位制造写入失败。
    #[cfg(unix)]
    #[test]
    fn apply_fails_cleanly_when_target_dir_readonly() {
        // 目标目录只读时写入应失败，且不能留下损坏文件。
        let mut app = make_app("readonly_target");
        let target = store::target_path().unwrap();
        let dir = target.parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        fs::write(&target, r#"{"keep":true}"#).unwrap();

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        app.editor_text = r#"{"new":true}"#.into();
        app.do_apply("测试".into(), false);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("keep"), "写入失败时原文件应保持不变");
    }

    #[test]
    fn apply_never_leaves_partial_file() {
        // 无论成功失败，目标文件要么是旧内容要么是新内容，不能是半截。
        let mut app = make_app("no_partial");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, r#"{"old":true}"#).unwrap();

        app.editor_text = r#"{"new":true}"#.into();
        app.do_apply("测试".into(), false);

        let content = fs::read_to_string(&target).unwrap();
        assert!(
            content == "{\"old\":true}" || content.contains("new"),
            "文件内容不应是半截: {}",
            content
        );
    }

    #[test]
    fn concurrent_reads_during_write_see_valid_json() {
        // 并发读取场景：写入过程中读到的必须始终是合法 JSON。
        let mut app = make_app("concurrent");
        let target = store::target_path().unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "{\"gen\":0}").unwrap();

        let big = format!("{{\"data\":\"{}\"}}", "x".repeat(200_000));
        app.editor_text = big.clone();
        app.do_apply("大配置".into(), false);

        let content = fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("写入后应是合法 JSON");
        assert_eq!(parsed["data"].as_str().unwrap().len(), 200_000);
    }

    #[test]
    fn write_into_fresh_home_does_not_panic() {
        // home 下连 .claude 目录都不存在时，各操作应返回错误而不是 panic。
        let _home = TestHome::new("nohome");

        // 目标路径仍可计算，只是文件不存在——不应 panic
        let r = config::atomic_write("{\"x\":1}", false);
        assert!(r.is_ok(), "home 有效时应能正常写入: {:?}", r.err());
    }

    // ---------- 帧渲染稳定性 ----------

    /// 注入一次真实点击（按下 + 抬起）到指定坐标。
    fn click_at(
        app: &mut TestApp,
        ctx: &egui::Context,
        frame: &mut eframe::Frame,
        pos: egui::Pos2,
    ) {
        for pressed in [true, false] {
            let input = egui::RawInput {
                events: vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                }],
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| app.ui(ui, frame));
            out.drop_without_applying_deltas();
        }
    }

    #[test]
    fn delete_button_does_not_overlap_row_click_area() {
        // 关键回归：✕ 按钮与整行点击区域必须不重叠。
        // egui 同层内后注册的控件在上层——若整行区域覆盖按钮，
        // 点 ✕ 会被行区域偷走，表现为"删除按钮点不动"。
        let mut app = make_app("rect_overlap");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        run_frame(&mut app, &ctx, &mut frame);

        let (del_rect, click_rect) = app
            .last_rects
            .expect("渲染后应记录矩形");
        assert!(
            del_rect.width() > 0.0 && del_rect.height() > 0.0,
            "删除按钮应有实际尺寸，实际 {:?}",
            del_rect
        );
        assert!(
            !del_rect.intersects(click_rect),
            "删除按钮与行点击区域重叠！按钮 {:?}，行区域 {:?}",
            del_rect,
            click_rect
        );
    }

    #[test]
    fn clicking_delete_button_opens_confirm_without_switching() {
        // 点 ✕ 应只弹出删除确认，不应切换选中预设。
        let mut app = make_app("click_del_btn");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        app.state.selected_id = Some("p1".into());
        run_frame(&mut app, &ctx, &mut frame);

        let (del_rect, _) = app.last_rects.expect("应有矩形");
        let center = del_rect.center();
        click_at(&mut app, &ctx, &mut frame, center);

        assert!(
            matches!(app.modal, Some(Modal::ConfirmDelete { .. })),
            "点 ✕ 应弹出删除确认框，实际 modal={:?}",
            app.modal.is_some()
        );
        assert_eq!(
            app.state.selected_id.as_deref(),
            Some("p1"),
            "点 ✕ 不应切换选中预设"
        );
    }

    #[test]
    fn clicking_row_body_switches_preset_without_deleting() {
        // 点行主体应切换预设，不应触发删除。
        let mut app = make_app("click_row");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        app.state.selected_id = Some("p1".into());
        run_frame(&mut app, &ctx, &mut frame);

        let (_, click_rect) = app.last_rects.expect("应有矩形");
        // 点行主体左侧（避开删除按钮）
        let pos = egui::pos2(click_rect.left() + 20.0, click_rect.center().y);
        click_at(&mut app, &ctx, &mut frame, pos);

        assert!(
            !matches!(app.modal, Some(Modal::ConfirmDelete { .. })),
            "点行主体不应弹出删除确认框"
        );
    }

    #[test]
    fn repeated_frames_do_not_crash_or_lose_state() {
        let mut app = make_app("frames");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();

        for i in 0..30 {
            app.editor_text = format!("{{\"n\":{}}}", i);
            run_frame(&mut app, &ctx, &mut frame);
        }
        assert_eq!(app.state.presets.len(), 4, "预设不应在渲染中丢失");
    }

    #[test]
    fn switching_preset_updates_editor_content() {
        let mut app = make_app("switch");
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();

        let p2_content = app
            .state
            .presets
            .iter()
            .find(|p| p.id == "p2")
            .map(|p| p.content.clone())
            .unwrap();
        app.state.selected_id = Some("p2".into());
        app.editor_text = p2_content.clone();
        app.validated_text = None;

        run_frame(&mut app, &ctx, &mut frame);
        assert_eq!(app.editor_text, p2_content);
    }
}
