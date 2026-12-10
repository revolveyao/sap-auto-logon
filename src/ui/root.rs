//! 主视图：卡片网格 + 右侧状态栏，全部操作走右键菜单与弹框。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::component::label::Label;
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, WindowExt as _};
use rust_i18n::t;
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::core::settings::AppSettings;
use crate::landscape::model::{Landscape, Service, ServiceKind, TreeNode};
use crate::services::shcut::{self, LoginRequest};
use crate::ui::card::Card;

/// 顶栏高度，单位 rem（1 rem = 主题基准字号）。
const TITLE_BAR: f32 = 2.5;

/// 连点两下算双击的时间窗。比系统默认的 500ms 略宽，手慢也能连上。
const DOUBLE_CLICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(600);

/// 更新对话框处在哪一步。对话框按它换内容：等决定、等下载、等确认安装，
/// 每一步都只有一个主操作，用户不用猜现在发生了什么。
#[derive(Clone)]
enum UpdateStage {
    /// 发现新版本，等用户决定下不下载。
    Available,
    /// 正在下载安装包。
    Downloading { received: u64, total: Option<u64> },
    /// 安装包已在本地，等用户确认安装。
    Ready { path: PathBuf },
}

/// 更新流程：检查、下载、安装三步的状态机。
///
/// 单独做成实体而不是挂在 `RootView` 上，是因为对话框的构建闭包只在打开时跑一次；
/// 进度条和按钮必须挂在会自己重绘的实体上，否则界面会停在打开那一刻。
struct UpdateFlow {
    release: Option<crate::services::update::Release>,
    stage: UpdateStage,
    /// 上一次操作失败的原因，就地显示在对话框里。
    error: Option<String>,
    /// 正在检查或下载，避免重复点击。
    busy: bool,
}

impl UpdateFlow {
    fn new() -> Self {
        Self {
            release: None,
            stage: UpdateStage::Available,
            error: None,
            busy: false,
        }
    }

    /// 查新版本。`manual` 区分手动点和启动时自动查：自动查没新版本、没网都保持安静，
    /// 否则每次开机都要弹一句「已经是最新」。
    fn check(&mut self, manual: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();

        let this = cx.entity().clone();
        cx.spawn_in(window, async move |_weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::services::update::check() })
                .await;
            let _ = this.update_in(cx, |flow, window, cx| {
                flow.busy = false;
                match result {
                    Ok(Some(release)) => {
                        // 上一轮已经下好的安装包直接复用，不必再下一次。
                        flow.stage = match crate::services::update::cached_setup(&release) {
                            Some(path) => UpdateStage::Ready { path },
                            None => UpdateStage::Available,
                        };
                        flow.error = None;
                        flow.release = Some(release);
                        flow.open_dialog(window, cx);
                    }
                    Ok(None) if manual => window.push_notification(
                        (NotificationType::Success, t!("app.update_latest").to_string()),
                        cx,
                    ),
                    Ok(None) => {}
                    Err(error) if manual => window.push_notification(
                        (
                            NotificationType::Error,
                            t!("app.update_failed", error = error.to_string()).to_string(),
                        ),
                        cx,
                    ),
                    Err(error) => log::warn!("自动检查更新失败：{error}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开更新对话框。框体只搭一次，内容由本实体渲染，状态一变就重绘。
    fn open_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(release) = self.release.clone() else {
            return;
        };
        let body = cx.entity().clone();
        window.open_dialog(cx, move |dialog, window, _cx| {
            dialog
                .title(t!("app.update_title", version = release.version.clone()).to_string())
                .w(dialog_width(window, 28.75))
                .child(body.clone())
        });
    }

    /// 下载安装包。进度写进 `stage`，界面靠本实体的重绘跟着走。
    ///
    /// 下载是阻塞的：字节数经共享原子变量回传，再由一个 UI 侧的轮询转成刷新——
    /// 在下载线程里直接更新视图会撞 gpui 的借用检查。
    fn start_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let Some(release) = self.release.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        self.stage = UpdateStage::Downloading {
            received: 0,
            total: None,
        };
        cx.notify();

        let received = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let finished = Arc::new(AtomicBool::new(false));

        {
            let received = received.clone();
            let total = total.clone();
            let finished = finished.clone();
            let this = cx.entity().clone();
            cx.spawn_in(window, async move |_weak, cx| loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(120))
                    .await;
                if finished.load(Ordering::Relaxed) {
                    break;
                }
                let (got, len) = (
                    received.load(Ordering::Relaxed),
                    total.load(Ordering::Relaxed),
                );
                let alive = this.update_in(cx, |flow, _window, cx| {
                    // 收尾可能已经先一步把阶段改成 Ready，这里再写回会卡在进度条上。
                    if matches!(flow.stage, UpdateStage::Downloading { .. }) {
                        flow.stage = UpdateStage::Downloading {
                            received: got,
                            total: (len > 0).then_some(len),
                        };
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            })
            .detach();
        }

        let this = cx.entity().clone();
        cx.spawn_in(window, async move |_weak, cx| {
            let (report_received, report_total) = (received.clone(), total.clone());
            let result = cx
                .background_executor()
                .spawn(async move {
                    let settings = crate::core::settings::AppSettings::load();
                let route = settings.general.update_route;
                let proxy = settings.general.update_proxy;
                crate::services::update::download(&release, &route, &proxy, move |got, len| {
                        report_received.store(got, Ordering::Relaxed);
                        report_total.store(len.unwrap_or(0), Ordering::Relaxed);
                    })
                })
                .await;
            finished.store(true, Ordering::Relaxed);
            let _ = this.update_in(cx, |flow, _window, cx| {
                flow.busy = false;
                match result {
                    Ok(path) => {
                        flow.stage = UpdateStage::Ready { path };
                        flow.error = None;
                    }
                    Err(error) => {
                        log::warn!("更新：下载失败 {error}");
                        // 退回「可下载」那一步并就地报错：重试不必重新查版本。
                        flow.stage = UpdateStage::Available;
                        flow.error = Some(
                            t!("app.update_failed", error = error.to_string()).to_string(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 安装：拉起安装器后必须退出，脚本要先结束本进程才能覆盖文件。
    fn install(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let UpdateStage::Ready { path } = self.stage.clone() else {
            return;
        };
        match crate::services::update::run_installer(&path) {
            Ok(()) => {
                log::info!("更新：已拉起安装器，退出当前进程");
                cx.quit();
            }
            Err(error) => {
                log::warn!("更新：拉起安装器失败 {error}");
                self.error = Some(t!("app.update_failed", error = error.to_string()).to_string());
                cx.notify();
            }
        }
    }
}

impl Render for UpdateFlow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let notes = match self.release.as_ref() {
            Some(release) if !release.notes.trim().is_empty() => release
                .notes
                .lines()
                .take(12)
                .collect::<Vec<_>>()
                .join("\n"),
            _ => t!("app.update_no_notes").to_string(),
        };

        // 版本与更新说明三个阶段都在，进度和按钮在它下面变。
        let mut body = div()
            .flex()
            .flex_col()
            .gap(rems(0.75))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(rems(0.5))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(
                                t!("app.current_version", version = env!("CARGO_PKG_VERSION"))
                                    .to_string(),
                            ),
                    )
                    .child(div().text_xs().child(notes)),
            );

        match &self.stage {
            UpdateStage::Downloading { received, total } => {
                let (received, total) = (*received, *total);
                let percent = total
                    .map(|total| (received as f32 / total.max(1) as f32 * 100.).clamp(0., 100.));
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(rems(0.375))
                        .child(
                            div()
                                .text_xs()
                                .child(t!("app.update_downloading").to_string()),
                        )
                        .child(
                            Progress::new("update-progress")
                                .small()
                                .value(percent.unwrap_or(0.))
                                // 总长未知时退回不确定态的滑动条，而不是停在 0%。
                                .loading(percent.is_none())
                                .accessibility_label(t!("app.update_downloading").to_string()),
                        )
                        .child(
                            div()
                                .text_size(rems(0.6875))
                                .text_color(muted)
                                .child(progress_text(received, total)),
                        ),
                );
            }
            UpdateStage::Ready { .. } => {
                body = body
                    .child(div().text_xs().child(t!("app.update_ready").to_string()));
            }
            UpdateStage::Available => {}
        }

        if let Some(message) = self.error.clone() {
            body = body
                .child(div().text_size(rems(0.6875)).text_color(danger).child(message));
        }

        let this = cx.entity().clone();
        let cancel = Button::new("update-later")
            .label(t!("app.cancel").to_string())
            .on_click(|_, window, cx| window.close_dialog(cx));

        // 动作行：任何时刻只有一个主操作。
        let actions = match &self.stage {
            UpdateStage::Available => {
                let download = this.clone();
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(rems(0.5))
                    .child(cancel)
                    .child(
                        Button::new("update-download")
                            .primary()
                            .label(t!("app.update_install").to_string())
                            // 不关对话框：同一个框就地变成进度条。
                            .on_click(move |_, window, cx| {
                                download.update(cx, |flow, cx| flow.start_download(window, cx));
                            }),
                    )
            }
            UpdateStage::Ready { .. } => {
                let install = this.clone();
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(rems(0.5))
                    .child(cancel)
                    .child(
                        Button::new("update-install-now")
                            .primary()
                            .label(t!("app.update_install_now").to_string())
                            .on_click(move |_, window, cx| {
                                install.update(cx, |flow, cx| flow.install(window, cx));
                            }),
                    )
            }
            // 下载期间不给按钮：没有真正的取消能力时，一个「取消」按钮是假承诺。
            UpdateStage::Downloading { .. } => div().flex().flex_row().justify_end().gap(rems(0.5)),
        };

        body.child(actions)
    }
}

/// 新建快捷方式的草稿：选中的目标文件夹与基础系统。
#[derive(Clone)]
struct NewShortcut {
    folder_id: String,
    base_id: String,
}

pub struct RootView {
    settings: AppSettings,
    /// 主题库（每套主题一个文件）与当前正在使用的那套。
    book: crate::core::colors::ThemeBook,
    landscape: Option<Landscape>,
    tray: Option<crate::platform::tray::Tray>,
    selected: Option<String>,
    status: String,
    /// 已保存密码的快捷方式 uuid（启动时批量查一次凭据）
    password_ready: HashSet<String>,
    /// 客户端号的 6 色循环表（landscape 变化时重建）
    client_colors: HashMap<String, usize>,
    /// 当前悬停的卡片（卡片的过渡动画靠它驱动）
    hovered_card: Option<String>,
    /// 目录选择的后台结果通道（None = 没有正在进行的挑选）
    folder_picker_rx: Option<std::sync::mpsc::Receiver<Option<String>>>,
    /// 凭据扫描的后台结果通道`r
    cred_rx: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    /// 结果写回哪个输入框：true = 编辑弹框，false = 新建弹框
    folder_picker_edit: bool,
    /// 选中计数：每次选中自增，旧的自动清除定时器据此判断是否过期
    select_generation: u64,
    /// 上一次点击的卡片与时刻。双击登录靠它判定，见 `click_card`。
    last_click: Option<(String, std::time::Instant)>,
    /// 本次运行里每个快捷方式上次登录的结果：true 成功 / false 失败
    last_result: HashMap<String, bool>,
    /// 正在等待输入密码的快捷方式 uuid；Some 时显示密码弹框
    password_target: Option<String>,
    /// 设置弹框是否打开
    settings_target: bool,
    settings_logdir: Entity<InputState>,
    /// 正在等待确认删除的快捷方式 uuid
    delete_target: Option<String>,
    /// 正在编辑参数的快捷方式 uuid
    editing: Option<String>,
    edit_name: Entity<InputState>,
    edit_client: Entity<InputState>,
    edit_user: Entity<InputState>,
    edit_language: Entity<InputState>,
    edit_workdir: Entity<InputState>,
    /// 新建快捷方式草稿；Some 时显示新建弹框
    creating: Option<NewShortcut>,
    new_name: Entity<InputState>,
    new_client: Entity<InputState>,
    new_user: Entity<InputState>,
    new_language: Entity<InputState>,
    new_workdir: Entity<InputState>,
    new_reuse: Entity<bool>,
    set_autostart: Entity<bool>,
    set_logging: Entity<bool>,
    set_uuid: Entity<bool>,
    new_winmax: bool,
    /// 跟踪级别显示值：无跟踪 / 短 / 中 / 长
    new_trace: String,
    new_trace_select: Entity<SelectState<Vec<String>>>,
    new_winmax_select: Entity<SelectState<Vec<String>>>,
    new_language_select: Entity<SelectState<Vec<String>>>,
    /// 下拉选中的语言代码（LAISO），同步进 new_language 输入框供其余逻辑复用
    new_language_code: String,
    new_folder_select: Entity<SelectState<Vec<String>>>,
    new_base_select: Entity<SelectState<Vec<String>>>,
    /// 显示文本 → uuid，Select 只回传文本，靠它反查目标
    new_folder_map: Vec<(String, String)>,
    new_base_map: Vec<(String, String)>,
    /// 当前选中基础系统的名字，用于自动拼标题
    new_base_name: String,
    /// 上一次自动拼出来的标题：与它不同说明用户手动改过，不再覆盖
    auto_name: String,
    settings_material_select: Entity<SelectState<Vec<String>>>,
    settings_route_select: Entity<SelectState<Vec<String>>>,
    settings_proxy_select: Entity<SelectState<Vec<String>>>,
    settings_language_select: Entity<SelectState<Vec<String>>>,
    settings_loglevel_select: Entity<SelectState<Vec<String>>>,
    alias_input: Entity<InputState>,
    alias_target: Option<String>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    remember: bool,
    /// 更新流程（检查 / 下载 / 安装），更新对话框显示的就是它。
    update: Entity<UpdateFlow>,
    /// 每次启动自动检查更新。
    set_auto_check: Entity<bool>,
    /// 全局快捷键的运行时状态。`None` = 管理器都没建起来（系统拒绝），
    /// 此时录制按钮会如实说「不可用」。
    hotkey: Option<crate::platform::hotkey::Hotkey>,
    /// 设置弹框里正等用户按下组合键。录制期间按键整场归我们，
    /// 见 `on_keystroke`。
    hotkey_recording: bool,
    /// 录制态与上一次失败的原因，显示在录制按钮下面。
    hotkey_hint: Option<String>,
    /// 应用级按键拦截：录制组合键、主窗口里按数字键登录都靠它。
    ///
    /// 不用 `capture_key_down` 挂在根元素上：那只在焦点落进本视图时触发，
    /// 而录制时焦点在弹框上。拦截器与焦点无关。
    _keystrokes: Subscription,
}

impl RootView {
    pub fn new(
        mut settings: AppSettings,
        tray: Option<crate::platform::tray::Tray>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let alias_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.alias_placeholder").to_string()));
        let username_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.account_placeholder").to_string()));
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("app.password_placeholder").to_string())
                .masked(true)
        });

        let edit_name = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.name_placeholder").to_string()));
        let edit_client = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.client_placeholder").to_string()));
        let edit_user = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.user_placeholder").to_string()));
        let edit_language = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.language_placeholder").to_string()));
        let edit_workdir = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.workdir_placeholder").to_string()));

        let new_name = cx.new(|cx| InputState::new(window, cx).placeholder("名称"));
        let new_client = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.client_placeholder").to_string()));
        let new_user = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.user_placeholder").to_string()));
        let new_language = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.language_placeholder").to_string()));
        let new_workdir = cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.workdir_placeholder").to_string()));
        let settings_logdir =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("app.log_dir_placeholder").to_string()));

        let new_reuse = cx.new(|_| true);
        let set_autostart = cx.new(|_| settings.general.autostart);
        let set_logging = cx.new(|_| settings.general.logging);
        let set_uuid = cx.new(|_| settings.sap.use_uuid);
        let set_auto_check = cx.new(|_| settings.general.auto_check_update);
        // 先把想要的主题 id 取出来：settings 随后会被移进视图。
        let preferred_theme = settings.general.theme_id.clone();
        let update = cx.new(|_| UpdateFlow::new());
        let new_folder_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let new_base_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));

        // 静态下拉选项用 Vec<String>（它自带 SearchableListItem 实现）。
        let new_trace_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    "无跟踪".to_string(),
                    "级别1：错误".to_string(),
                    "级别2：错误和警告".to_string(),
                    "级别3：全部（诊断跟踪）".to_string(),
                ],
                Some(IndexPath::default()),
                window,
                cx,
            )
        });

        let new_winmax_select = cx.new(|cx| {
            SelectState::new(
                vec!["普通窗口".to_string(), "最大化的".to_string()],
                Some(IndexPath::new(1)),
                window,
                cx,
            )
        });

        // 语言选项在打开新建弹框时按界面语言重建（名称要跟着 i18n 走）。
        let new_language_select = cx.new(|cx| {
            SelectState::new(Vec::<String>::new(), None, window, cx)
        });


        let settings_material_select = cx.new(|cx| {
            let index = match settings.general.material.as_str() {
                "acrylic" => 1,
                "opaque" => 2,
                _ => 0,
            };
            SelectState::new(
                vec!["Mica".to_string(), "亚克力".to_string(), "不透明".to_string()],
                Some(IndexPath::new(index)),
                window,
                cx,
            )
        });
        let settings_route_select = cx.new(|cx| {
            let index = if settings.general.update_route == "github" { 1 } else { 0 };
            SelectState::new(
                vec![
                    t!("app.update_route_proxy").to_string(),
                    t!("app.update_route_github").to_string(),
                ],
                Some(IndexPath::new(index)),
                window,
                cx,
            )
        });
        let settings_proxy_select = cx.new(|cx| {
            let presets = crate::services::update::PROXY_PRESETS;
            let index = presets
                .iter()
                .position(|preset| *preset == settings.general.update_proxy.trim())
                .unwrap_or(0);
            SelectState::new(
                presets.iter().map(|preset| preset.to_string()).collect(),
                Some(IndexPath::new(index)),
                window,
                cx,
            )
        });
        let settings_language_select = cx.new(|cx| {
            let index = match settings.general.language.as_str() {
                "zh_CN" | "zh-CN" => 1,
                "en" => 2,
                _ => 0,
            };
            SelectState::new(
                vec!["跟随系统".to_string(), "简体中文".to_string(), "English".to_string()],
                Some(IndexPath::new(index)),
                window,
                cx,
            )
        });
        let settings_loglevel_select = cx.new(|cx| {
            // 值仍按 log 的级别名存，界面给中文：这里的字符串只是给人看的。
            let index = match settings.general.log_level.as_str() {
                "warn" => 1,
                "info" => 2,
                "debug" => 3,
                "trace" => 4,
                _ => 0,
            };
            SelectState::new(
                vec![
                    "错误".to_string(),
                    "警告".to_string(),
                    "信息".to_string(),
                    "调试".to_string(),
                    "跟踪".to_string(),
                ],
                Some(IndexPath::new(index)),
                window,
                cx,
            )
        });

        // 全局快捷键**默认不启用**：第一次打开既不注册热键、也不写系统的禁用
        // 列表、更不弹提示。勾了设置里那个开关才动系统（见 `set_hotkey_enabled`）。
        let hotkey = if settings.shortcuts.enabled {
            match crate::platform::hotkey::Hotkey::start(&settings.shortcuts.open_window) {
                Ok(hotkey) => Some(hotkey),
                Err(error) => {
                    log::warn!("全局快捷键不可用：{error}");
                    None
                }
            }
        } else {
            None
        };

        // 配置是 `Win+W` 这类组合时它正被资源管理器占着（`RegisterHotKey` 直接返回
        // 「已被占用」）：把字母写进系统的 `DisabledHotkeys`，资源管理器下次启动就
        // 不再占它。启用的那一支才做这件事；关着的时候反而要把上次写进去的字母
        // 摘回来——外壳快捷键该还给 Windows。
        let configured = settings.shortcuts.open_window.trim().to_string();
        let wanted = crate::platform::hotkey::win_letter(&configured);
        if settings.shortcuts.enabled {
            release_shell_letter(&mut settings, wanted);
            let in_effect = hotkey
                .as_ref()
                .is_some_and(|hotkey| hotkey.is_active_value(&configured));
            if let Some(letter) = wanted {
                if !in_effect {
                    suppress_shell_letter(&mut settings, letter);
                }
            }
        } else {
            release_shell_letter(&mut settings, None);
        }

        // 应用级按键拦截：录制组合键与「按数字键登录」都要在全窗口范围里看按键，
        // 而它们都不能依赖焦点落在某个元素上。
        let keystroke_view = cx.entity().downgrade();
        let keystrokes = cx.intercept_keystrokes(move |event, window, cx| {
            keystroke_view
                .update(cx, |view, cx| {
                    view.on_keystroke(&event.keystroke, window, cx)
                })
                .ok();
        });

        let mut view = Self {
            settings,
            landscape: None,
            tray,
            selected: None,
            status: "就绪".into(),
            password_ready: HashSet::new(),
            client_colors: HashMap::new(),
            hovered_card: None,
            folder_picker_rx: None,
            cred_rx: None,
            folder_picker_edit: false,
            select_generation: 0,
            last_click: None,
            last_result: HashMap::new(),
            password_target: None,
            settings_target: false,
            settings_logdir,
            delete_target: None,
            editing: None,
            edit_name,
            edit_client,
            edit_user,
            edit_language,
            edit_workdir,
            creating: None,
            new_name,
            new_client,
            new_user,
            new_language,
            new_workdir,
            new_reuse,
            set_autostart,
            set_logging,
            set_uuid,
            new_winmax: true,
            new_trace: "无跟踪".into(),
            new_trace_select,
            new_winmax_select,
            new_language_select,
            new_language_code: String::new(),
            new_folder_select,
            new_base_select,
            new_folder_map: Vec::new(),
            new_base_map: Vec::new(),
            new_base_name: String::new(),
            auto_name: String::new(),
            settings_material_select,
            settings_route_select,
            settings_proxy_select,
            settings_language_select,
            settings_loglevel_select,
            alias_input,
            alias_target: None,
            username_input: username_input.clone(),
            password_input: password_input.clone(),
            remember: true,
            book: {
                let mut book = crate::core::colors::ThemeBook::load(&preferred_theme);
                book.migrate_legacy();
                book.seed_presets();
                book
            },
            update,
            set_auto_check,
            hotkey,
            hotkey_recording: false,
            hotkey_hint: None,
            _keystrokes: keystrokes,
        };
        view.reload(cx);

        // 把已经开着的 SAP 会话窗口的任务栏图标按系统标识换掉。
        crate::platform::taskbar::apply_session_icons(
            &view.settings.roles,
            view.colors().palette(cx.theme().is_dark()),
        );

        // 材质是否真的落到 DWM 上，肉眼判断不可靠：启动时读回一次记进日志。
        log::info!(
            "窗口背景读回：{:?}（2 = Mica）",
            crate::platform::window::backdrop_type()
        );
        // 启动时就把保存的主题档套上。`theme::init` 固定从浅色起步，不在这里套一次
        // 的话，保存的深色档要等系统外观变化才生效，云母也会停在浅色变体。
        view.apply_theme(window, cx);

        // 「跟随系统」必须跟到运行中的切换：外观变化由窗口通知，这里重切主题。
        let this = cx.entity().downgrade();
        window
            .observe_window_appearance(move |window, cx| {
                let appearance = window.appearance();
                this.update(cx, |view, cx| view.follow_system_appearance(appearance, cx))
                    .ok();
            })
            .detach();

        cx.subscribe_in(
            &username_input,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_credentials(window, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &password_input,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_credentials(window, cx);
                }
            },
        )
        .detach();

        // Select 的选中结果走事件回写，不回调外部闭包。
        cx.subscribe_in(
            &view.new_trace_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.new_trace = value.clone();
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.new_winmax_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.new_winmax = value == "最大化的";
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.settings_route_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.settings.general.update_route = if value.contains("GitHub") {
                        "github"
                    } else {
                        "proxy"
                    }
                    .to_string();
                    let _ = this.settings.save();
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.settings_proxy_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.settings.general.update_proxy = value.clone();
                    let _ = this.settings.save();
                    cx.notify();
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &view.settings_material_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.settings.general.material = match value.as_str() {
                        "亚克力" => "acrylic",
                        "不透明" => "opaque",
                        _ => "mica",
                    }
                    .to_string();
                    let _ = this.settings.save();
                    // 材质是窗口属性，能当场换掉，不必重启。
                    let appearance = material_appearance(&this.settings.general.material);
                    window.set_background_appearance(appearance);
                    // 根表面的底色要跟着一起切：不透明档必须铺色，否则交换链清屏
                    // 是不透明黑，不铺就是一块黑窗。
                    crate::ui::surface::set_opaque(matches!(
                        appearance,
                        gpui_kit::WindowBackgroundAppearance::Opaque
                    ));
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.settings_language_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.settings.general.language = match value.as_str() {
                        "English" => "en",
                        "简体中文" => "zh_CN",
                        _ => "",
                    }
                    .to_string();
                    let _ = this.settings.save();
                    let locale = this.settings.locale();
                    rust_i18n::set_locale(locale);
                    gpui_kit::component::set_locale(locale);
                    cx.refresh_windows();
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.settings_loglevel_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.settings.general.log_level = match value.as_str() {
                        "警告" => "warn",
                        "信息" => "info",
                        "调试" => "debug",
                        "跟踪" => "trace",
                        _ => "error",
                    }
                    .to_string();
                    let _ = this.settings.save();
                    this.status = t!("app.settings_restart").to_string();
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.new_client,
            window,
            |this, _input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_new_name(window, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &view.new_language,
            window,
            |this, _input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_new_name(window, cx);
                }
            },
        )
        .detach();

        view.start_tray_events(window, cx);
        view.start_hotkey_watch(cx);
        // 启动时**不**弹任何与快捷键有关的提示：默认没启用，要弹也只在用户自己
        // 勾上开关的那一刻弹（见 `set_hotkey_enabled`）。顺带一提，构造期间也
        // 不能碰 `window.push_notification`——组件状态要等本视图返回之后才建。

        // 启动后查一次新版本：等窗口先画出来再查，不和启动抢带宽。
        // 没有新版本、或者根本没网，都保持安静——开机弹一句「已经是最新」是噪音。
        if view.settings.general.auto_check_update {
            let this = cx.entity().clone();
            cx.spawn_in(window, async move |_weak, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(3))
                    .await;
                let _ = this.update_in(cx, |view, window, cx| view.check_update(false, window, cx));
            })
            .detach();
        }

        view
    }

    /// 托盘事件：库的回调把它们投递进通道，这里在主线程取走并执行。
    /// 用 spawn（不绑定窗口）：窗口收进托盘后这条通道必须继续活着。
    fn start_tray_events(&self, _window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().clone();
        let events = crate::platform::tray::install_event_handlers();
        cx.spawn(async move |_weak_view, cx| loop {
            let Ok(event) = events.recv().await else {
                break;
            };
            // 与原先「一次只执行一个动作」一致：积压的事件丢掉。
            while events.try_recv().is_ok() {}
            let action =
                cx.update(|cx| this.update(cx, |view, _cx| view.action_for_event(&event)));
            let Some(action) = action else {
                continue;
            };
            log::info!("tray action: {action:?}");

            match action {
                crate::platform::tray::TrayAction::Quit => {
                    let _ = cx.update(|cx| cx.quit());
                    return;
                }
                crate::platform::tray::TrayAction::Settings => {
                    // 先把窗口显示出来（不依赖 gpui 的窗口句柄），再弹设置。
                    crate::platform::window::show();
                    let _ = cx.update(|cx| {
                        log::info!("tray settings: {} window(s)", cx.windows().len());
                        for handle in cx.windows() {
                            let result = handle.update(cx, |_root, window, cx| {
                                // ShowWindow 之后 gpui 可能还认为窗口不可见，
                                // 不重绘的话恢复出来的是一张空窗口。
                                window.refresh();
                                let _ = this.update(cx, |view, cx| {
                                    view.open_settings_dialog(window, cx);
                                });
                            });
                            if result.is_err() {
                                log::warn!("tray settings: window update failed");
                            }
                        }
                    });
                }
                crate::platform::tray::TrayAction::ShowWindow => {
                    // 直接按进程找 HWND 显示，窗口隐藏时 gpui 的 handle 可能已失效。
                    cx.update(show_window);
                }
            }
        })
        .detach();
    }

    /// 全局快捷键的等待循环：按下就把主窗口叫到前台。
    ///
    /// 阻塞在热键事件的通道上（见 `platform::hotkey::wait_press`），事件一到就醒，
    /// 不是轮询。**录制态不响应**：用户正把那个组合「录」进去，此刻让它生效只会
    /// 把焦点从设置弹框里抢走。
    ///
    /// 启动时一个组合都没注册上也要起这条循环：用户可能在设置里录一个新的，
    /// 那时没有第二条循环去消费事件，新注册的键就会「按了没反应」。
    fn start_hotkey_watch(&self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        cx.spawn(async move |_weak, cx| loop {
            // 等待放在后台执行器上：堵住的是一个工作项，不是这条任务。
            let pressed = cx
                .background_executor()
                .spawn(async { crate::platform::hotkey::wait_press() })
                .await;
            if this.upgrade().is_none() {
                break;
            }
            if !pressed {
                continue;
            }
            let recording = this
                .update(cx, |view, _cx| view.hotkey_recording)
                .unwrap_or(false);
            if recording {
                continue;
            }
            log::info!("全局快捷键触发：显示主窗口");
            cx.update(show_window);
        })
        .detach();
    }

    /// 「启用全局快捷键」开关。
    ///
    /// 勾上才注册、也才在需要时接管 `Win+字母`（写系统的 `DisabledHotkeys`）；
    /// 取消就整个摘掉，连那个字母也还给 Windows——只有我们加的才摘。
    fn set_hotkey_enabled(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.shortcuts.enabled = enabled;
        let _ = self.settings.save();
        self.hotkey_recording = false;
        self.hotkey_hint = None;

        if !enabled {
            // 丢掉运行时状态即撤销注册（manager 一 drop，注册随之失效）。
            self.hotkey = None;
            release_shell_letter(&mut self.settings, None);
            let message = t!("app.hotkey_disabled").to_string();
            self.status = message.clone();
            self.toast(message, NotificationType::Success, window, cx);
            cx.notify();
            return;
        }

        let configured = self.settings.shortcuts.open_window.trim().to_string();
        let wanted = crate::platform::hotkey::win_letter(&configured);
        self.hotkey = match crate::platform::hotkey::Hotkey::start(&configured) {
            Ok(hotkey) => Some(hotkey),
            Err(error) => {
                log::warn!("全局快捷键不可用：{error}");
                None
            }
        };
        let in_effect = self
            .hotkey
            .as_ref()
            .is_some_and(|hotkey| hotkey.is_active_value(&configured));

        let (message, kind) = if let Some(letter) = wanted {
            release_shell_letter(&mut self.settings, wanted);
            if !in_effect && suppress_shell_letter(&mut self.settings, letter) {
                // 接管写进去了，但资源管理器得下次启动才读它。
                let pending = t!("app.hotkey_shell_pending").to_string();
                self.hotkey_hint = Some(pending.clone());
                (pending, NotificationType::Warning)
            } else {
                (t!("app.hotkey_enabled").to_string(), NotificationType::Success)
            }
        } else {
            (t!("app.hotkey_enabled").to_string(), NotificationType::Success)
        };
        self.status = message.clone();
        self.toast(message, kind, window, cx);
        cx.notify();
    }

    /// 应用级按键拦截：录制组合键，或者主窗口里按 1-9 直连固定的快捷方式。
    ///
    /// 拦截器在任何窗口、任何焦点下都会触发，所以这两条判断都得写在这里：
    /// 弹框里与输入框里的数字是用户在打字，不是快捷键。
    fn on_keystroke(&mut self, keystroke: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        // 录制只在设置弹框开着时有效。弹框被取消/点遮罩关掉之后这个标志必须
        // 自己消失，否则按键会一直被吞掉，界面上看就是「键盘没反应」。
        if self.hotkey_recording {
            if window.has_active_dialog(cx) {
                // 录制期间按下的键属于我们：不拦的话 Esc 会把弹框关掉、
                // Enter 会顺带激活焦点所在的控件。
                cx.stop_propagation();
                self.record_hotkey(keystroke, window, cx);
                return;
            }
            self.hotkey_recording = false;
            self.hotkey_hint = None;
        }

        if window.has_active_dialog(cx) || window.has_focused_input(cx) {
            return;
        }
        if !self.settings.shortcuts.number_keys {
            return;
        }
        let Some(index) = number_key(keystroke) else {
            return;
        };
        if self.login_pinned(index, window, cx) {
            cx.stop_propagation();
        }
    }

    /// 「录制」按钮被点：接下来按下的组合键都算它的。
    fn start_hotkey_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 没启用就没什么可录的（按钮本来就是灰的，这里兜一道）。
        if !self.settings.shortcuts.enabled {
            return;
        }
        // 没有弹框时录制态没有任何界面能反映它，进入就只会吞按键。
        if !window.has_active_dialog(cx) {
            return;
        }
        self.hotkey_recording = true;
        self.hotkey_hint = None;
        cx.notify();
    }

    fn stop_hotkey_record(&mut self, cx: &mut Context<Self>) {
        self.hotkey_recording = false;
        self.hotkey_hint = None;
        cx.notify();
    }

    /// 录制中收到一个按键。
    ///
    /// 约定与 clippi / ClipX 一致：`Esc` 取消、`Backspace` / `Delete` 清除、
    /// 只按了修饰键就继续等。比手敲文本框少一整类错误——大小写、加号两侧的空格、
    /// `Esc` 与 `Escape` 混用，而这些写错的代价都是「按了没反应」。
    fn record_hotkey(&mut self, keystroke: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        let key = keystroke.key.to_ascii_lowercase();
        if key == "escape" {
            self.stop_hotkey_record(cx);
            return;
        }
        if key == "backspace" || key == "delete" {
            self.apply_hotkey("", t!("app.hotkey_cleared").to_string(), window, cx);
            return;
        }
        let Some(combination) = crate::platform::hotkey::from_keystroke(keystroke) else {
            // 只按了修饰键，或那个键不在可用的名字表里：继续等下一个。
            self.hotkey_hint = Some(t!("app.hotkey_needs_modifier").to_string());
            cx.notify();
            return;
        };
        // 被别的程序占着的组合，和写法错误的症状一模一样（注册失败 → 按了没反应），
        // 所以在按下的这一刻问一句系统，当场让人换一个。
        //
        // 两个例外不探测：
        // * 录的正好是**当前生效**的那个：它正被我们自己占着，探测必然失败；
        // * `Win+W` 这一族归资源管理器，探测同样必然失败，而那不是「打扰」而是
        //   要接管——交给 `apply_hotkey` 去写系统的禁用列表。
        let already_active = self
            .hotkey
            .as_ref()
            .is_some_and(|hotkey| hotkey.is_active_value(&combination));
        let shell_owned = crate::platform::hotkey::win_letter(&combination).is_some();
        if !already_active && !shell_owned {
            if let Err(error) = crate::platform::hotkey::probe_registerable(&combination) {
                log::info!("快捷键 `{combination}` 已被占用：{error}");
                self.hotkey_hint = Some(t!("app.hotkey_occupied").to_string());
                cx.notify();
                return;
            }
        }
        self.apply_hotkey(&combination, t!("app.hotkey_saved").to_string(), window, cx);
    }

    /// 写入并立刻生效。
    ///
    /// 不等设置弹框的「保存」：全局快捷键是当场就能验证的东西，录完按下就该有
    /// 反应；弹框里材质、语言、下载线路那几个下拉也是这个规矩（选中即生效、即落盘）。
    /// 否则取消弹框会让界面显示的、实际注册的、配置里记的三者各说各话。
    fn apply_hotkey(
        &mut self,
        combination: &str,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wanted = crate::platform::hotkey::win_letter(combination);
        if self.hotkey.is_none() {
            // 启动时管理器可能建不起来，这里再试一次（现在是主线程的消息循环里）。
            self.hotkey = crate::platform::hotkey::Hotkey::start("").ok();
        }
        let result = match self.hotkey.as_mut() {
            Some(hotkey) => hotkey.update(combination),
            None => Err(t!("app.hotkey_unavailable").to_string()),
        };
        self.hotkey_recording = false;
        match result {
            Ok(()) => {
                self.settings.shortcuts.open_window = combination.to_string();
                // 现在才动注册表：只有换成功了才把上一次为 `Win+字母` 加的那一个
                // 摘掉，换失败（旧组合装回去）时不该让系统那边先少一个字母。
                release_shell_letter(&mut self.settings, wanted);
                let _ = self.settings.save();
                self.hotkey_hint = None;
                self.status = message.clone();
                self.toast(message, NotificationType::Success, window, cx);
            }
            Err(error) => {
                // `Win+W` 这类组合归资源管理器，注册不上是必然的：把字母写进系统的
                // 禁用列表，配置照存——资源管理器下次启动后才轮到我们。这不是失败，
                // 但也确实还没生效，所以要说清楚。
                if let Some(letter) = wanted {
                    // 换了字母就得以新的为准：先摘上一次加的那个（`suppressed` 只记一个）。
                    release_shell_letter(&mut self.settings, wanted);
                    if suppress_shell_letter(&mut self.settings, letter) {
                        self.settings.shortcuts.open_window = combination.to_string();
                        let _ = self.settings.save();
                        let pending = t!("app.hotkey_shell_pending").to_string();
                        self.hotkey_hint = Some(pending.clone());
                        self.status = pending.clone();
                        self.toast(pending, NotificationType::Warning, window, cx);
                        cx.notify();
                        return;
                    }
                }
                // 其他情况如实报错：失败时 `update` 已经把旧组合装回去了，配置也保持原样。
                log::warn!("全局快捷键没能生效：{error}");
                self.hotkey_hint = Some(error.clone());
                self.status = error.clone();
                self.toast(error, NotificationType::Error, window, cx);
            }
        }
        cx.notify();
    }

    /// 配置的 `Win+字母` 还没接管过来（等资源管理器重启）时的说明：一句短的。
    ///
    /// 返回 `None` 表示没有这件事：没启用、组合不是 `Win+字母`，或者它已经生效了。
    fn pending_shell_hotkey(&self) -> Option<String> {
        if !self.settings.shortcuts.enabled {
            return None;
        }
        let configured = self.settings.shortcuts.open_window.trim();
        // 不是 `Win+字母` 就没有「接管」这回事。
        crate::platform::hotkey::win_letter(configured)?;
        let hotkey = self.hotkey.as_ref()?;
        if hotkey.is_active_value(configured) {
            return None;
        }
        Some(t!("app.hotkey_shell_pending").to_string())
    }

    /// 登录「最近登录」里固定的第 `index` 个（从 0 数）。没有这个位置返回 `false`。
    fn login_pinned(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(id) = self.pinned_entries().get(index).cloned() else {
            return false;
        };
        log::info!("数字键直连固定项 #{}：{id}", index + 1);
        self.login_service(id, window, cx);
        true
    }

    /// 「最近登录」里固定的候选项，顺序与卡片区一致（就是 `pinned` 的顺序）。
    ///
    /// 过滤规则与卡片区同源：快捷方式被删掉、或者那条已经不是快捷方式，
    /// 就不占号——否则按键会落到一个看不见的项上。
    fn pinned_entries(&self) -> Vec<String> {
        let Some(landscape) = &self.landscape else {
            return Vec::new();
        };
        let mut ids: Vec<String> = Vec::new();
        for id in &self.settings.window.pinned {
            if ids.iter().any(|known| known == id) {
                continue;
            }
            if landscape
                .service(id)
                .is_some_and(|service| service.is_shortcut())
            {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// 固定项 → 卡片上的序号（1 起）。只有前 9 个：数字键只有 1-9。
    fn pin_numbers(&self) -> HashMap<String, usize> {
        if !self.settings.shortcuts.number_keys {
            return HashMap::new();
        }
        self.pinned_entries()
            .into_iter()
            .take(9)
            .enumerate()
            .map(|(index, id)| (id, index + 1))
            .collect()
    }

    fn action_for_event(
        &self,
        event: &crate::platform::tray::TrayEvent,
    ) -> Option<crate::platform::tray::TrayAction> {
        self.tray.as_ref().and_then(|tray| tray.action_for_event(event))
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.reload_data(cx);
        // 先用上次扫描的缓存点亮状态灯，后台扫描再校正（错了就变灰）。
        if let Some(path) = crate::landscape::locate::landscape_path() {
            self.password_ready = crate::core::cache::load_password_ready(&path)
                .into_iter()
                .collect();
        }
        self.start_credential_scan(cx);
    }

    /// 凭据扫描放后台线程：49 个 CredReadW 在 UI 线程上要一两秒。
    /// 结果经 channel 回传，主线程轮询后更新状态灯，启动不被拖慢。
    fn start_credential_scan(&mut self, cx: &mut Context<Self>) {
        let Some(landscape) = &self.landscape else {
            return;
        };
        let uuids: Vec<String> = landscape
            .services
            .iter()
            .map(|service| service.uuid.clone())
            .collect();
        if uuids.is_empty() {
            return;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ready: Vec<String> = uuids
                .into_iter()
                .filter(|uuid| {
                    crate::core::cred::load(&crate::core::cred::target_for(uuid)).is_some()
                })
                .collect();
            let _ = tx.send(ready);
        });
        self.cred_rx = Some(rx);

        let this = cx.entity().downgrade();
        cx.spawn(async move |_weak, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(200))
                .await;
            let done = this
                .update(cx, |view, cx| {
                    let Some(rx) = &view.cred_rx else {
                        return true;
                    };
                    match rx.try_recv() {
                        Ok(ready) => {
                            view.cred_rx = None;
                            if let Some(path) = crate::landscape::locate::landscape_path() {
                                crate::core::cache::save_password_ready(&path, ready.clone());
                            }
                            view.password_ready = ready.into_iter().collect();
                            cx.notify();
                            true
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => false,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            view.cred_rx = None;
                            true
                        }
                    }
                })
                .unwrap_or(true);
            if done {
                break;
            }
        })
        .detach();
    }

    /// 只重新解析 landscape，不查凭据——写回后调它，避免 49 次 CredReadW 拖慢保存。
    fn reload_data(&mut self, cx: &mut Context<Self>) {
        self.landscape = load_landscape();
        self.refresh_palettes();
        self.status = match &self.landscape {
            Some(landscape) => {
                let entries = count_entries(&landscape.tree);
                let folders = count_folders(&landscape.tree);
                // 快捷方式的判定规则一改就要能从日志看出效果，不必靠截图猜。
                log::info!(
                    "landscape: {} 个服务 / {} 个快捷方式 / {} 条树条目 / {} 个文件夹",
                    landscape.services.len(),
                    landscape
                        .services
                        .iter()
                        .filter(|service| service.is_shortcut())
                        .count(),
                    entries,
                    folders
                );
                format!("{} 个快捷方式 · {} 个文件夹", entries, folders)
            }
            None => "未找到 SAP Landscape 文件".into(),
        };
        cx.notify();
    }


    /// 客户端与语言的配色表：取 landscape 里出现过的全部取值，排序后按 6 色循环分配，
    /// 这样同一个客户端在任何卡片上颜色一致，且新增取值不会打乱已有顺序。
    fn refresh_palettes(&mut self) {
        let Some(landscape) = &self.landscape else {
            self.client_colors.clear();
            return;
        };
        let mut clients: Vec<String> = landscape
            .services
            .iter()
            .map(|service| service.client.trim().to_string())
            .filter(|client| !client.is_empty())
            .collect();
        clients.sort();
        clients.dedup();

        self.client_colors = clients
            .iter()
            .enumerate()
            .map(|(index, client)| (client.clone(), index % 6))
            .collect();
    }

    /// 选中卡片：3 秒后自动清除（用计数防止旧定时器清掉新选中）。
    fn select(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(service_id.clone());
        self.select_generation += 1;
        let generation = self.select_generation;
        cx.spawn(async move |weak_view, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            weak_view
                .update(cx, |view, cx| {
                    if view.select_generation == generation {
                        view.selected = None;
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
        self.selected = Some(service_id.clone());
        self.settings.window.last_service = service_id.clone();
        let bounds = window.bounds();
        self.settings.window.bounds = Some([
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        ]);
        let _ = self.settings.save();

        let mut user = String::new();
        let mut password = String::new();
        if let Some(landscape) = &self.landscape {
            if let Some(service) = landscape.service(&service_id) {
                user = service.user.clone();
            }
        }
        if self.remember {
            if let Some((saved_user, saved_password)) =
                crate::core::cred::load(&crate::core::cred::target_for(&service_id))
            {
                user = saved_user;
                password = saved_password;
            }
        }

        self.username_input.update(cx, |state, cx| {
            state.set_value(user, window, cx);
        });
        self.password_input.update(cx, |state, cx| {
            state.set_value(password, window, cx);
        });
        cx.notify();
    }

    /// 卡片的点击：先选中；同一张卡在双击窗内再点一次就直接登录。
    ///
    /// 不用 gpui 的 `on_double_click`：它按系统双击矩形判定（`SM_CXDOUBLECLK`，
    /// 默认每边 4 像素），两次点击之间手一抖就落空——两次明明都落在同一张卡上，
    /// 却只有第一次被当成单击，表现出来就是「双击经常没反应，右键反而能登录」。
    fn click_card(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        let double = self.last_click.as_ref().is_some_and(|(last, at)| {
            last == &service_id && now.duration_since(*at) <= DOUBLE_CLICK_INTERVAL
        });
        self.last_click = Some((service_id.clone(), now));
        self.select(service_id.clone(), window, cx);
        if double {
            // 清掉记录，免得三连击再触发一次登录。
            self.last_click = None;
            self.login_service(service_id, window, cx);
        }
    }

    /// 改状态栏提示并重画。直接写 `self.status` 不通知的话，提示在屏幕上不会出现，
    /// 失败看起来就是「点了没反应」。
    fn set_status(&mut self, message: String, cx: &mut Context<Self>) {
        self.status = message;
        cx.notify();
    }

    fn remember_recent(&mut self, service_id: &str) {
        // 设成「禁止最近登录显示」的系统：登录成功也不进最近区。
        // 这条只管自动记录；用户自己把它固定下来仍会出现在最近区（那是明确动作）。
        if self
            .settings
            .no_recent
            .iter()
            .any(|id| id == service_id)
        {
            return;
        }
        let mut recent = self.settings.window.recent.clone();
        recent.retain(|id| id != service_id);
        recent.insert(0, service_id.to_string());
        recent.truncate(6);
        self.settings.window.recent = recent;
        let _ = self.settings.save();
    }

    /// 右键菜单：本轮「禁止最近登录显示」/「开启最近登录显示」。
    ///
    /// 禁止时顺手把它从现在最近区里拿掉——不然得等下次登录才看出效果；
    /// 固定项不动：固定是用户明确的动作，优先级高于这条自动记录规则。
    fn toggle_recent_ban(&mut self, service_id: &str) {
        if self
            .settings
            .no_recent
            .iter()
            .any(|id| id == service_id)
        {
            self.settings.no_recent.retain(|id| id != service_id);
        } else {
            self.settings.no_recent.push(service_id.to_string());
            self.settings.window.recent.retain(|id| id != service_id);
        }
        let _ = self.settings.save();
    }

    /// 最近区的「删除」：只从最近列表移除，不动 SAP 里的快捷方式。
    fn remove_recent(&mut self, service_id: &str) {
        self.settings.window.recent.retain(|id| id != service_id);
        self.settings.window.pinned.retain(|id| id != service_id);
        let _ = self.settings.save();
    }

    fn toggle_pin(&mut self, service_id: &str) {
        if self.settings.window.pinned.iter().any(|id| id == service_id) {
            self.settings.window.pinned.retain(|id| id != service_id);
        } else {
            self.settings.window.pinned.insert(0, service_id.to_string());
            if !self.settings.window.recent.iter().any(|id| id == service_id) {
                self.settings.window.recent.insert(0, service_id.to_string());
            }
        }
        let _ = self.settings.save();
    }

    /// 上移 / 下移最近登录里的顺序（`delta` 为 -1 或 1）。
    fn move_recent(&mut self, service_id: &str, delta: isize) {
        // 固定项的显示顺序由 pinned 列表决定，改 recent 不会有效果。
        let list = if self
            .settings
            .window
            .pinned
            .iter()
            .any(|id| id == service_id)
        {
            &mut self.settings.window.pinned
        } else {
            &mut self.settings.window.recent
        };
        if let Some(index) = list.iter().position(|id| id == service_id) {
            let target = index as isize + delta;
            if target >= 0 && (target as usize) < list.len() {
                list.swap(index, target as usize);
                let _ = self.settings.save();
            }
        }
    }

    fn confirm_new_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(creating) = self.creating.clone() else {
            return false;
        };
        let Some(landscape) = &self.landscape else {
            return false;
        };
        let Some(base) = landscape.service(&creating.base_id).cloned() else {
            self.status = "基础系统已不存在".into();
            cx.notify();
            return false;
        };
        let work_dir = self.new_workdir.read(cx).value().trim().to_string();

        let client = self.new_client.read(cx).value().trim().to_string();
        if client.len() != 3 || !client.chars().all(|c| c.is_ascii_digit()) {
            self.status = t!("app.client_invalid").to_string();
            self.show_error_dialog(t!("app.client_invalid").to_string(), window, cx);
            return false;
        }
        let user = self.new_user.read(cx).value().trim().to_string();
        let language = {
            let value = self.new_language.read(cx).value().trim().to_string();
            if value.is_empty() {
                self.settings.sap.default_language.clone()
            } else {
                value
            }
        };
        let mut name = self.new_name.read(cx).value().trim().to_string();
        if name.is_empty() || name == base.name {
            name = format!("{}_{}_{}", base.name, client, language);
        }

        let service = Service {
            uuid: uuid::Uuid::new_v4().to_string(),
            name,
            description: base.name.clone(),
            kind: ServiceKind::Reference,
            systemid: base.systemid.clone(),
            client,
            user,
            language,
            server: String::new(),
            msid: String::new(),
            routerid: String::new(),
            link: base.uuid.clone(),
            reuse: *self.new_reuse.read(cx),
            sncop: match self.new_trace.as_str() {
                "级别1：错误" => "1".to_string(),
                "级别2：错误和警告" => "2".to_string(),
                "级别3：全部（诊断跟踪）" => "3".to_string(),
                _ => String::new(),
            },
            winmax: self.new_winmax,
            work_dir,
            shortcut: true,
        };
        let item_uuid = uuid::Uuid::new_v4().to_string();
        let folder_id = creating.folder_id.clone();

        let Some(path) = crate::landscape::locate::landscape_path() else {
            self.status = t!("app.landscape_not_found").to_string();
            cx.notify();
            return false;
        };
        if crate::landscape::write::sap_logon_running() {
            self.status = t!("app.sap_logon_running").to_string();
            self.show_error_dialog(t!("app.sap_logon_running").to_string(), window, cx);
            return false;
        }

        let result = std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|text| {
                crate::landscape::write::add_shortcut(&text, &folder_id, &service, &item_uuid)
            })
            .and_then(|updated| {
                crate::landscape::write::save_atomic(&path, &updated).map(|_| ())
            });

        match result {
            Ok(()) => {
                self.creating = None;
                self.settings.sap.last_base_service = base.uuid.clone();
                let _ = self.settings.save();
                self.status = t!("app.created_restart", name = service.name).to_string();
                self.toast(self.status.clone(), NotificationType::Success, window, cx);
                self.reload_data(cx);
                true
            }
            Err(error) => {
                let message = t!("app.create_failed", error = error.to_string()).to_string();
                self.status = message.clone();
                self.show_error_dialog(message, window, cx);
                false
            }
        }
    }

    fn begin_edit(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(service) = self
            .landscape
            .as_ref()
            .and_then(|landscape| landscape.service(&service_id))
            .cloned()
        else {
            return;
        };
        self.edit_name.update(cx, |state, cx| {
            state.set_value(service.name, window, cx);
        });
        self.edit_client.update(cx, |state, cx| {
            state.set_value(service.client, window, cx);
        });
        self.edit_user.update(cx, |state, cx| {
            state.set_value(service.user, window, cx);
        });
        self.edit_language.update(cx, |state, cx| {
            state.set_value(service.language, window, cx);
        });
        self.edit_workdir.update(cx, |state, cx| {
            state.set_value(service.work_dir, window, cx);
        });
        self.editing = Some(service_id);
        self.open_edit_dialog(window, cx);
    }

    /// 编辑参数：标准 Dialog，五个输入框与保存/取消按钮。
    fn open_edit_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().clone();
        let name = self.edit_name.clone();
        let client = self.edit_client.clone();
        let user = self.edit_user.clone();
        let language = self.edit_language.clone();
        let workdir = self.edit_workdir.clone();
        let muted = cx.theme().muted_foreground;

        window.open_dialog(cx, move |dialog, window, _cx| {
            let confirm = this.clone();
            let row = |label: String, input: &Entity<InputState>| {
                div()
                    .flex()
                    .items_center()
                    .gap(rems(0.625))
                    .pb(rems(0.625))
                    .child(
                        div()
                            .w(rems(4.5))
                            .text_xs()
                            .text_color(muted)
                            .child(label),
                    )
                    .child(div().flex_1().child(Input::new(input)))
            };
            dialog
                .title(t!("app.edit_params").to_string())
                .w(dialog_width(window, 35.0))
                .child(row(t!("app.name").to_string(), &name))
                .child(row(t!("app.client").to_string(), &client))
                .child(row(t!("app.user").to_string(), &user))
                .child(row(t!("app.language").to_string(), &language))
                .child({
                    let pick_this = this.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap(rems(0.625))
                        .pb(rems(0.625))
                        .child(
                            div()
                                .w(rems(4.5))
                                .text_xs()
                                .text_color(muted)
                                .child(t!("app.work_dir").to_string()),
                        )
                        .child(div().flex_1().child(Input::new(&workdir)))
                        .child(
                            Button::new("pick-edit-workdir")
                                .label("📁")
                                .on_click(move |_, window, cx| {
                                    pick_this.update(cx, |view, cx| {
                                        view.pick_workdir(true, window, cx);
                                    });
                                }),
                        )
                })
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("edit-cancel")
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("edit-save")
                                .primary()
                                .label(t!("app.save").to_string())
                                .on_click(move |_, window, cx| {
                                    let saved =
                                        confirm.update(cx, |view, cx| view.confirm_edit(window, cx));
                                    if saved {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
    }

    /// 保存编辑：只改用户能改的那几个属性，走与删除相同的写回路径。
    fn confirm_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(service_id) = self.editing.clone() else {
            return false;
        };
        let Some(mut service) = self
            .landscape
            .as_ref()
            .and_then(|landscape| landscape.service(&service_id))
            .cloned()
        else {
            return false;
        };

        service.name = self.edit_name.read(cx).value().trim().to_string();
        service.client = self.edit_client.read(cx).value().trim().to_string();
        service.user = self.edit_user.read(cx).value().trim().to_string();
        service.language = self.edit_language.read(cx).value().trim().to_string();
        service.work_dir = self.edit_workdir.read(cx).value().trim().to_string();

        if service.name.is_empty() || service.client.is_empty() {
            self.status = t!("app.title_required").to_string();
            self.show_error_dialog(t!("app.title_required").to_string(), window, cx);
            return false;
        }

        let Some(path) = crate::landscape::locate::landscape_path() else {
            self.status = t!("app.landscape_not_found").to_string();
            self.show_error_dialog(t!("app.landscape_not_found").to_string(), window, cx);
            return false;
        };
        if crate::landscape::write::sap_logon_running() {
            self.status = t!("app.sap_logon_running").to_string();
            self.show_error_dialog(t!("app.sap_logon_running").to_string(), window, cx);
            return false;
        }

        let result = std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|text| crate::landscape::write::update_shortcut(&text, &service))
            .and_then(|updated| {
                crate::landscape::write::save_atomic(&path, &updated).map(|_| ())
            });

        match result {
            Ok(()) => {
                self.editing = None;
                self.status = t!("app.saved_restart").to_string();
                self.toast(self.status.clone(), NotificationType::Success, window, cx);
                self.reload_data(cx);
                true
            }
            Err(error) => {
                let message = t!("app.save_failed", error = error.to_string()).to_string();
                self.status = message.clone();
                self.show_error_dialog(message, window, cx);
                false
            }
        }
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.settings.general.log_dir.clone();
        self.settings_logdir.update(cx, |state, cx| {
            state.set_value(current, window, cx);
        });
        self.settings_target = true;
        self.open_settings_dialog(window, cx);
    }

    /// 主题配色。
    ///
    /// 左边是主题库（可滚动列表，每行带三色预览），右边是这套主题的名称与 28 个色号
    /// （同样可滚动，两栏各自独立滚动）。
    fn open_theme_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::color_picker::{ColorPicker, ColorPickerState};


        let start = self.book.current_id().to_string();
        let Some(theme) = self.book.find(&start).cloned() else {
            return;
        };

        // 每种模式 28 个槽：6 组循环色 ×(底/字) + 4 个角色色 ×(底/字)
        // + 卡片 7 色 + 窗口底色。
        const PER_MODE: usize = 28;
        let mut pickers: Vec<Entity<ColorPickerState>> = Vec::with_capacity(PER_MODE * 2);
        for hex in color_slots(&theme.colors) {
            let color: gpui_kit::Hsla = crate::core::colors::rgba(&hex).into();
            pickers.push(cx.new(|cx| ColorPickerState::new(window, cx).default_value(color)));
        }
        let pickers = std::rc::Rc::new(pickers);
        // 派生用的基色选择器必须独立：复用一个色号槽会让同一个 ColorPickerState
        // 在同一帧出现两次，gpui 的 a11y 树会因为节点 id 重复直接 panic。
        let hue_start: gpui_kit::Hsla = crate::core::colors::rgba(
            theme
                .colors
                .derive_base
                .as_deref()
                .unwrap_or(&theme.colors.light.card.selected_background),
        )
        .into();
        let hue_state = cx.new(|cx| ColorPickerState::new(window, cx).default_value(hue_start));

        let editing = cx.new(|_| start);
        let name_state = cx.new(|cx| {
            InputState::new(window, cx).default_value(theme.name.clone())
        });
        let left_scroll = gpui_kit::ScrollHandle::new();
        let right_scroll = gpui_kit::ScrollHandle::new();
        let dark_tab = cx.new(|_| false);
        let this = cx.entity().clone();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let left_scroll = left_scroll.clone();
            let right_scroll = right_scroll.clone();
            let dark = *dark_tab.read(cx);
            let muted = cx.theme().muted_foreground;
            let base = if dark { PER_MODE } else { 0 };
            let editing_id = editing.read(cx).clone();
            let current = this.read(cx).book.find(&editing_id).cloned();
            let read_only = current.as_ref().map(|theme| theme.builtin).unwrap_or(true);
            let name = current
                .as_ref()
                .map(|theme| theme.name.clone())
                .unwrap_or_default();

            let save_this = this.clone();
            let reset_this = this.clone();
            let new_this = this.clone();
            let import_this = this.clone();
            let export_this = this.clone();
            let delete_this = this.clone();
            let switch_view = this.clone();
            let save_pickers = pickers.clone();
            let switch_pickers = pickers.clone();
            let s_new = (this.clone(), pickers.clone(), editing.clone(), name_state.clone(), hue_state.clone());
            let s_import = (this.clone(), pickers.clone(), editing.clone(), name_state.clone(), hue_state.clone());
            let s_reset = (this.clone(), pickers.clone(), editing.clone(), name_state.clone(), hue_state.clone());
            let s_delete = (this.clone(), pickers.clone(), editing.clone(), name_state.clone(), hue_state.clone());
            let save_name = name_state.clone();
            let save_hue = hue_state.clone();
            let apply_this = this.clone();
            let id_for_apply = editing_id.clone();
            let editing_state = editing.clone();
            let id_for_delete = editing_id.clone();
            let id_for_export = editing_id.clone();
            let id_for_save = editing_id.clone();

            let label = |text: String| {
                div()
                    .w(rems(5.0))
                    .text_size(rems(0.75))
                    .text_color(muted)
                    .child(text)
            };
            let tab = |text: String, value: bool, id: &'static str| {
                let state = dark_tab.clone();
                let button = Button::new(id).small().label(text);
                let button = if dark == value { button.primary() } else { button };
                button.on_click(move |_, _window, cx| {
                    state.update(cx, |flag, cx| {
                        *flag = value;
                        cx.notify();
                    });
                })
            };
            // 一个色槽：只读主题显示静态色块，可改主题给选择器。
            // 只读主题也用同一个组件渲染：外观与可编辑时完全一致。
            // （内置主题的写入在保存时被拦住，不靠改渲染来区分。）
            let slot = |index: usize| {
                ColorPicker::new(&pickers[index]).w(rems(3.5))
            };


            // 主题库：左栏竖排列表，每行「三色预览条 + 名称」。
            let mut library = div()
                .id("theme-library")
                .flex()
                .track_scroll(&left_scroll)
                .overflow_y_scroll()
                .flex_col()
                .gap(rems(0.25))
                ;
            for theme in this.read(cx).book.themes() {
                let id = theme.id.clone();
                let highlight = theme.id == editing_id;
                let in_use = theme.id == this.read(cx).book.current_id();
                let preview = {
                    let palette = theme.colors.palette(dark);
                    let card = crate::core::colors::rgba(&palette.card.background);
                    let selected = crate::core::colors::rgba(&palette.card.selected_background);
                    let role = crate::core::colors::rgba(&palette.role.dev.fg);
                    div()
                        .flex()
                        .flex_row()
                        .gap(rems(0.125))
                        .child(div().w(rems(0.5)).h(rems(1.125)).rounded(rems(0.125)).bg(card))
                        .child(div().w(rems(0.5)).h(rems(1.125)).rounded(rems(0.125)).bg(selected))
                        .child(div().w(rems(0.5)).h(rems(1.125)).rounded(rems(0.125)).bg(role))
                };
                let mut row = div()
                    .id(format!("theme-row-{}", theme.id))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(rems(0.5))
                    .px(rems(0.375))
                    .py(rems(0.25))
                    .rounded(rems(0.25))
                    .cursor_pointer()
                    .child(preview)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(rems(0.875))
                            .child(theme.name.clone()),
                    );
                if in_use {
                    row = row.child(div().text_size(rems(0.75)).text_color(muted).child("●"));
                }
                if theme.builtin {
                    row = row.child(div().text_size(rems(0.75)).child("🔒"));
                }
                if highlight {
                    row = row.bg(muted.opacity(0.16));
                }
                let target = id.clone();
                let editing_slot = editing_state.clone();
                let switch_view = switch_view.clone();
                let switch_pickers = switch_pickers.clone();
                let name_for_row = name_state.clone();
                let hue_for_row = hue_state.clone();
                library = library.child(row.on_click(move |_, window, cx| {
                    let Some(colors) = switch_view
                        .read(cx)
                        .book
                        .find(&target)
                        .map(|theme| theme.colors.clone())
                    else {
                        return;
                    };
                    let name = switch_view
                        .read(cx)
                        .book
                        .find(&target)
                        .map(|theme| theme.name.clone())
                        .unwrap_or_default();
                    for (index, hex) in color_slots(&colors).iter().enumerate() {
                        if let Some(picker) = switch_pickers.get(index) {
                            let color: gpui_kit::Hsla = crate::core::colors::rgba(hex).into();
                            picker.update(cx, |state, cx| state.set_value(color, window, cx));
                        }
                    }
                    name_for_row.update(cx, |state, cx| state.set_value(name, window, cx));
                    let base_hex = colors
                        .derive_base
                        .clone()
                        .unwrap_or_else(|| colors.light.card.selected_background.clone());
                    let base_color: gpui_kit::Hsla =
                        crate::core::colors::rgba(&base_hex).into();
                    hue_for_row.update(cx, |state, cx| state.set_value(base_color, window, cx));
                    let target = target.clone();
                    editing_slot.update(cx, |slot, cx| {
                        *slot = target;
                        cx.notify();
                    });
                    switch_view.update(cx, |_, cx| cx.notify());
                }));
            }

            // 左栏：主题库列表 + 底部操作。
            let left = div()
                .w(rems(13.0))
                .h(rems(34.0))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(rems(0.25))
                .pr(rems(0.75))
                .border_r_1()
                .border_color(muted.opacity(0.25))
                .child(
                    div()
                        .text_size(rems(0.6875))
                        .text_color(muted)
                        .child(t!("app.theme_library").to_string()),
                )
                .child(library);

            // 右栏：名称、浅深、派生、色号（独立滚动）。
            let mut right = div()
                .id("theme-details")
                .track_scroll(&right_scroll)
                .overflow_y_scroll()
                .w(rems(27.0))
                .flex_shrink_0()
                .h(rems(34.0))
                .pl(rems(0.75))
                .flex()
                .flex_col()
                .gap(rems(0.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(rems(0.5))
                        .child(label(t!("app.theme_name").to_string()))
                        .child(
                            div().flex_1().min_w_0().child(if read_only {
                                div()
                                    .text_size(rems(0.8125))
                                    .child(format!(
                                        "{}（{}）",
                                        name,
                                        t!("app.theme_builtin").to_string()
                                    ))
                                    .into_any_element()
                            } else {
                                Input::new(&name_state).into_any_element()
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(rems(0.5))
                        .child(tab(t!("app.theme_light").to_string(), false, "theme-tab-light"))
                        .child(tab(t!("app.theme_dark").to_string(), true, "theme-tab-dark")),
                );

            // 派生：给一个基色，按其色相**覆盖当前主题**的整套配色（不新建、不落盘，
            // 点「保存」才写文件）。
            if !read_only {
                let hue_picker = hue_state.clone();
                let derive_pickers = pickers.clone();
                let derive_view = this.clone();
                right = right.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(rems(0.5))
                        .child(label(t!("app.theme_derive").to_string()))
                        .child(ColorPicker::new(&hue_picker).w(rems(3.5)))
                        .child(
                            Button::new("theme-derive")
                                .small()
                                .label(t!("app.theme_derive_run").to_string())
                                .on_click(move |_, window, cx| {
                                    let Some(color) = hue_picker.read(cx).value() else {
                                        return;
                                    };
                                    let rgba = gpui_kit::Rgba::from(color);
                                    let hue = crate::core::colors::hue_from_rgb(
                                        rgba.r, rgba.g, rgba.b,
                                    );
                                    let colors = crate::core::colors::derive_from_color(hue);
                                    for (index, hex) in color_slots(&colors).iter().enumerate() {
                                        if let Some(picker) = derive_pickers.get(index) {
                                            let value: gpui_kit::Hsla =
                                                crate::core::colors::rgba(hex).into();
                                            picker.update(cx, |state, cx| {
                                                state.set_value(value, window, cx)
                                            });
                                        }
                                    }
                                    derive_view.update(cx, |_, cx| cx.notify());
                                }),
                        ),
                );
            }

            // 表头：说明每行两个色块分别是底色和文字色。
            right = right.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(rems(0.5))
                    .child(div().w(rems(5.0)))
                    .child(
                        div()
                            .w(rems(3.5))
                            .text_size(rems(0.625))
                            .text_color(muted)
                            .child(t!("app.color_bg").to_string()),
                    )
                    .child(
                        div()
                            .w(rems(3.5))
                            .text_size(rems(0.625))
                            .text_color(muted)
                            .child(t!("app.color_fg").to_string()),
                    ),
            );

            for index in 0..6 {
                right = right.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(rems(0.5))
                        .child(label(t!("app.client_color", index = index + 1).to_string()))
                        .child(slot(base + index * 2))
                        .child(slot(base + index * 2 + 1)),
                );
            }
            for (offset, name) in [
                t!("app.role_dev").to_string(),
                t!("app.role_qas").to_string(),
                t!("app.role_prd").to_string(),
                t!("app.role_other").to_string(),
            ]
            .into_iter()
            .enumerate()
            {
                right = right.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(rems(0.5))
                        .child(label(name))
                        .child(slot(base + 12 + offset * 2))
                        .child(slot(base + 13 + offset * 2)),
                );
            }
            for (label_text, offset) in [
                (t!("app.card_background").to_string(), 20usize),
                (t!("app.card_border").to_string(), 21),
                (t!("app.card_hover").to_string(), 22),
                (t!("app.card_selected_background").to_string(), 23),
                (t!("app.card_selected_border").to_string(), 24),
                (t!("app.card_foreground").to_string(), 25),
                (t!("app.card_muted_foreground").to_string(), 26),
                (t!("app.shell_surface").to_string(), 27),
            ] {
                right = right.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(rems(0.5))
                        .child(label(label_text))
                        .child(slot(base + offset)),
                );
            }

            dialog
                .title(t!("app.theme_colors").to_string())
                .w(dialog_width(_window, 46.0))
                .child(div().flex().flex_row().child(left).child(right))
                .child( 
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("theme-new")
                                .small()
                                .label(t!("app.theme_new").to_string())
                                .on_click(move |_, window, cx| {
                                    let base = new_this.read(cx).colors().clone();
                                    new_this.update(cx, |view, cx| view.new_theme(base, cx));
                                    sync_theme_editor(
                                        &s_new.0, &s_new.1, &s_new.2, &s_new.3, &s_new.4, window, cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("theme-import")
                                .small()
                                .label(t!("app.theme_import").to_string())
                                .on_click(move |_, window, cx| {
                                    import_this.update(cx, |view, cx| {
                                        view.import_theme(window, cx)
                                    });
                                    sync_theme_editor(
                                        &s_import.0, &s_import.1, &s_import.2, &s_import.3, &s_import.4, window, cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("theme-export")
                                .small()
                                .label(t!("app.theme_export").to_string())
                                .on_click(move |_, window, cx| {
                                    let id = id_for_export.clone();
                                    export_this.update(cx, |view, cx| view.export_theme(&id, window, cx));
                                }),
                        )
                        .child(div().w(rems(0.75)))
                        .child(
                            Button::new("theme-reset")
                                .small()
                                .label(t!("app.reset_defaults").to_string())
                                .on_click(move |_, window, cx| {
                                    if read_only {
                                        return;
                                    }
                                    reset_this.update(cx, |view, cx| {
                                        view.apply_color_theme(
                                            crate::core::colors::BUILTIN_DEFAULT_ID, cx,
                                        )
                                    });
                                    sync_theme_editor(
                                        &s_reset.0, &s_reset.1, &s_reset.2, &s_reset.3, &s_reset.4, window, cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("theme-delete")
                                .small()
                                .label(t!("app.theme_delete").to_string())
                                .on_click(move |_, window, cx| {
                                    if read_only {
                                        return;
                                    }
                                    let id = id_for_delete.clone();
                                    delete_this.update(cx, |view, cx| view.delete_theme(id, cx));
                                    sync_theme_editor(
                                        &s_delete.0, &s_delete.1, &s_delete.2, &s_delete.3, &s_delete.4, window, cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("theme-apply")
                                .small()
                                .label(t!("app.theme_apply").to_string())
                                .on_click(move |_, window, cx| {
                                    let id = id_for_apply.clone();
                                    apply_this.update(cx, |view, cx| view.apply_color_theme(&id, cx));
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("theme-cancel")
                                .small()
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("theme-save")
                                .small()
                                .primary()
                                .label(t!("app.save").to_string())
                                .on_click(move |_, _window, cx| {
                                    if read_only {
                                        return;
                                    }
                                    let previous = save_this
                                        .read(cx)
                                        .book
                                        .find(&id_for_save)
                                        .map(|theme| theme.colors.clone())
                                        .unwrap_or_default();
                                    let mut colors = colors_from_pickers(&save_pickers, &previous, cx);
                                    if let Some(color) = save_hue.read(cx).value() {
                                        colors.derive_base =
                                            Some(crate::core::colors::to_hex(color));
                                    }
                                    let name = save_name
                                        .read(cx)
                                        .value()
                                        .to_string()
                                        .trim()
                                        .to_string();
                                    let id = id_for_save.clone();
                                    save_this.update(cx, |view, cx| {
                                        view.save_theme_colors(id, colors, name, cx)
                                    });
                                }),
                        ),
                )
                
        });
    }

    /// 切到某套主题：写 settings 并立刻生效。
    fn apply_color_theme(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.book.set_current(id) {
            return;
        }
        self.settings.general.theme_id = id.to_string();
        let _ = self.settings.save();
        crate::platform::taskbar::clear_icon_cache();
        crate::platform::taskbar::apply_session_icons(
            &self.settings.roles,
            self.colors().palette(cx.theme().is_dark()),
        );
        cx.notify();
    }

    /// 保存当前主题的颜色与名称。
    ///
    /// **不切换**正在使用的主题——要切换是「应用主题」的事。只有保存的正好是
    /// 当前正在用的那套时，才需要刷新界面让新颜色立刻生效。
    fn save_theme_colors(
        &mut self,
        id: String,
        colors: crate::core::colors::Colors,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(mut theme) = self.book.find(&id).cloned() else {
            return;
        };
        theme.colors = colors;
        if !name.is_empty() {
            theme.name = name;
        }
        if let Err(error) = self.book.save_theme(theme) {
            log::warn!("主题保存失败：{error}");
            self.set_status(t!("app.save_failed", error = error.to_string()).to_string(), cx);
            return;
        }
        if self.book.current_id() == id {
            crate::platform::taskbar::clear_icon_cache();
            crate::platform::taskbar::apply_session_icons(
                &self.settings.roles,
                self.colors().palette(cx.theme().is_dark()),
            );
        }
        cx.notify();
    }

    /// 新建一套主题：配色复制当前主题，名字取「主题 N」。
    fn new_theme(&mut self, colors: crate::core::colors::Colors, cx: &mut Context<Self>) {
        let theme = crate::core::colors::NamedTheme {
            id: uuid::Uuid::new_v4().to_string(),
            name: self.book.next_name(),
            builtin: false,
            colors,
        };
        let id = theme.id.clone();
        if let Err(error) = self.book.save_theme(theme) {
            log::warn!("新建主题失败：{error}");
            return;
        }
        self.apply_color_theme(&id, cx);
    }
    /// 导出：把该主题序列化成 JSON 文本复制到剪贴板。
    fn export_theme(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(theme) = self.book.find(id).cloned() else {
            return;
        };
        let Ok(text) = serde_json::to_string_pretty(&theme) else {
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
        self.toast(
            t!("app.theme_exported").to_string(),
            NotificationType::Success,
            window,
            cx,
        );
    }

    /// 导入：从剪贴板读 JSON，解析成一套主题加入主题库。
    ///
    /// 兼容三种形态：单套主题、旧整库（含 `themes` 数组）、只有 name+colors 的手写对象。
    /// 解析不了或配色不完整就直接拒绝，不做半吊子导入。
    fn import_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            self.toast(
                t!("app.theme_import_empty").to_string(),
                NotificationType::Warning,
                window,
                cx,
            );
            return;
        };
        let text = item.text().unwrap_or_default();
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            self.toast(
                t!("app.theme_import_failed").to_string(),
                NotificationType::Error,
                window,
                cx,
            );
            return;
        };

        let raw = if value.get("themes").is_some() {
            value["themes"].get(0).cloned().unwrap_or_default()
        } else {
            value
        };
        let Ok(mut theme) = serde_json::from_value::<crate::core::colors::NamedTheme>(raw) else {
            self.toast(
                t!("app.theme_import_failed").to_string(),
                NotificationType::Error,
                window,
                cx,
            );
            return;
        };
        // 配色必须完整才收：客户端 6 组是硬要求，缺了说明不是本程序的主题。
        if theme.colors.light.cycle.len() != 6 || theme.colors.dark.cycle.len() != 6 {
            self.toast(
                t!("app.theme_import_failed").to_string(),
                NotificationType::Error,
                window,
                cx,
            );
            return;
        }

        if theme.id.is_empty() || theme.id == crate::core::colors::BUILTIN_DEFAULT_ID {
            theme.id = uuid::Uuid::new_v4().to_string();
        }
        theme.builtin = false;
        if theme.name.trim().is_empty() {
            theme.name = self.book.next_name();
        }
        let id = theme.id.clone();
        if let Err(error) = self.book.save_theme(theme) {
            log::warn!("导入主题失败：{error}");
            self.toast(
                t!("app.theme_import_failed").to_string(),
                NotificationType::Error,
                window,
                cx,
            );
            return;
        }
        self.apply_color_theme(&id, cx);
        self.toast(
            t!("app.theme_imported").to_string(),
            NotificationType::Success,
            window,
            cx,
        );
    }
    /// 删除一套主题（内置主题与「默认」不可删）。
    fn delete_theme(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.book.remove_theme(&id) {
            return;
        }
        let current = self.book.current_id().to_string();
        self.apply_color_theme(&current, cx);
    }

    /// 某台系统的角色：手动指定优先，否则按系统标识推断。
    ///
    /// 键是**系统标识（SID）**：同一台系统的所有快捷方式、以及任务栏图标共用同一个角色。
    fn role_of(&self, systemid: &str) -> crate::core::role::SystemRole {
        self.settings
            .roles
            .get(systemid)
            .and_then(|key| crate::core::role::SystemRole::from_key(key))
            .unwrap_or_else(|| crate::core::role::SystemRole::detect(systemid))
    }

    /// 查看已保存的密码：默认打码，点「显示」才转明文——防止误露在屏幕上。
    fn show_saved_password(
        &mut self,
        service_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = crate::core::cred::target_for(&service_id);
        let saved = crate::core::cred::load(&target);
        // 这个框就是用来「忘了密码查一下」的：直接显示明文，另给一个复制按钮。
        let this = cx.entity().clone();

        window.open_dialog(cx, move |dialog, window, cx| {
            let muted = cx.theme().muted_foreground;
            let copy_this = this.clone();

            let label = move |text: String| {
                div()
                    .w(rems(5.0))
                    .text_size(rems(0.75))
                    .text_color(muted)
                    .child(text)
            };

            let mut body = div().flex().flex_col().gap(rems(0.5));
            match saved.clone() {
                Some((user, password)) => {
                    let copy_text = password.clone();
                    body = body
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(rems(0.5))
                                .child(label(t!("app.user").to_string()))
                                .child(div().text_size(rems(0.8125)).child(user)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(rems(0.5))
                                .child(label(t!("app.password").to_string()))
                                .child(div().text_size(rems(0.8125)).child(password))
                                .child(
                                    Button::new("copy-password")
                                        .small()
                                        .label(t!("app.copy_password").to_string())
                                        .on_click(move |_, window, cx| {
                                            let text = copy_text.clone();
                                            cx.write_to_clipboard(
                                                gpui_kit::ClipboardItem::new_string(text),
                                            );
                                            copy_this.update(cx, |view, cx| {
                                                view.toast(
                                                    t!("app.password_copied").to_string(),
                                                    NotificationType::Success,
                                                    window,
                                                    cx,
                                                )
                                            });
                                        }),
                                ),
                        );
                }
                None => {
                    body = body.child(
                        div()
                            .text_size(rems(0.75))
                            .text_color(muted)
                            .child(t!("app.no_saved_password").to_string()),
                    );
                }
            }

            dialog
                .title(t!("app.show_password").to_string())
                .w(dialog_width(window, 22.0))
                .child(body)
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .child(
                            Button::new("password-close")
                                .primary()
                                .label(t!("app.close").to_string())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
        });
    }
    /// 手动指定角色的入口：小对话框，四选一加「跟随识别」。
    fn begin_set_role(&mut self, systemid: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().clone();
        let service = systemid.clone();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let current = this.read(cx).settings.roles.get(&service).cloned();
            let mut body = div().flex().flex_col().gap(rems(0.25));
            for (role, key) in crate::core::role::SystemRole::choices() {
                let label = match role {
                    crate::core::role::SystemRole::Dev => t!("app.role_dev").to_string(),
                    crate::core::role::SystemRole::Qas => t!("app.role_qas").to_string(),
                    crate::core::role::SystemRole::Prd => t!("app.role_prd").to_string(),
                    crate::core::role::SystemRole::Other => t!("app.role_other").to_string(),
                };
                let owner = this.clone();
                let target = service.clone();
                let active = current.as_deref() == Some(key);
                let button = Button::new(format!("role-{}", role.key())).small().label(label);
                let button = if active { button.primary() } else { button };
                body = body.child(button.on_click(move |_, window, cx| {
                    let target = target.clone();
                    owner.update(cx, |view, cx| view.set_role(target, key.to_string(), cx));
                    window.close_dialog(cx);
                }));
            }
            let owner = this.clone();
            let target = service.clone();
            let auto = current.is_none();
            let button = Button::new("role-auto")
                .small()
                .label(t!("app.role_auto").to_string());
            let button = if auto { button.primary() } else { button };
            body = body.child(button.on_click(move |_, window, cx| {
                let target = target.clone();
                owner.update(cx, |view, cx| view.set_role(target, String::new(), cx));
                window.close_dialog(cx);
            }));
            dialog
                .title(t!("app.set_role").to_string())
                .w(dialog_width(_window, 18.0))
                .child(body)
        });
    }

    /// 写入/清除手动角色。空字符串表示「跟随识别」。
    fn set_role(&mut self, systemid: String, role: String, cx: &mut Context<Self>) {
        if role.is_empty() {
            self.settings.roles.remove(&systemid);
        } else {
            self.settings.roles.insert(systemid, role);
        }
        let _ = self.settings.save();
        cx.notify();
    }

    /// 当前正在使用的配色。
    fn colors(&self) -> &crate::core::colors::Colors {
        self.book.active()
    }
    /// 设置：标准 Dialog。
    fn open_settings_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().clone();
        let logdir = self.settings_logdir.clone();
        let material = self.settings_material_select.clone();
        let route_select = self.settings_route_select.clone();
        let proxy_select = self.settings_proxy_select.clone();
        let language = self.settings_language_select.clone();
        let loglevel = self.settings_loglevel_select.clone();
        let autostart = self.set_autostart.clone();
        let logging = self.set_logging.clone();
        let uuid = self.set_uuid.clone();
        let auto_check = self.set_auto_check.clone();
        // 「组窗口」这一整套只在 8.10+ 存在；是否已就绪要两项都满足才算。
        let taskbar_supported = crate::platform::system::supports_taskbar_group();
        let taskbar_ready = crate::platform::system::taskbar_grouped_by_system()
            && crate::platform::system::additional_title_info_enabled();
        let landscape_path = crate::landscape::locate::landscape_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "—".into());

        window.open_dialog(cx, move |dialog, window, cx| {
            let muted = cx.theme().muted_foreground;
            let theme = this.read(cx).settings.general.theme.clone();
            let autostart_value = *autostart.read(cx);
            let logging_value = *logging.read(cx);
            let uuid_value = *uuid.read(cx);
            let auto_check_value = *auto_check.read(cx);
            let autostart_click = autostart.clone();
            let logging_click = logging.clone();
            let uuid_click = uuid.clone();
            let auto_check_click = auto_check.clone();
            let save_this = this.clone();

            let row = |label: String, content: AnyElement| {
                div()
                    .flex()
                    .items_center()
                    .gap(rems(0.625))
                    .pb(rems(0.625))
                    .child(
                        div()
                            .w(rems(4.5))
                            .text_xs()
                            .text_color(muted)
                            .child(label),
                    )
                    .child(div().flex_1().child(content))
            };
            let theme_button = |value: &'static str, label: String, active: bool| {
                let target = this.clone();
                let button = Button::new(element_id("theme", value)).label(label);
                let button = if active { button.primary() } else { button };
                button.on_click(move |_, window, cx| {
                    target.update(cx, |view, cx| {
                        view.settings.general.theme = value.to_string();
                        let _ = view.settings.save();
                        view.apply_theme(window, cx);
                        cx.notify();
                    });
                })
            };

            dialog
                .title(t!("app.settings").to_string())
                .w(dialog_width(window, 35.0))
                .child(row(
                    t!("app.appearance").to_string(),
                    div()
                        .flex()
                        .flex_row()
                        .gap(rems(0.5))
                        .child(theme_button("system", t!("app.theme_system").to_string(), theme.is_empty() || theme == "system"))
                        .child(theme_button("light", t!("app.theme_light").to_string(), theme == "light"))
                        .child(theme_button("dark", t!("app.theme_dark").to_string(), theme == "dark"))
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.material").to_string(),
                    Select::new(&material).small().into_any_element(),
                ))
                .child(row(
                    t!("app.language").to_string(),
                    Select::new(&language).small().into_any_element(),
                ))
                .child(row(
                    t!("app.startup").to_string(),
                    Checkbox::new("set-autostart")
                        .checked(autostart_value)
                        .label(t!("app.autostart").to_string())
                        .on_click(move |value: &bool, _window, cx| {
                            autostart_click.update(cx, |state, cx| {
                                *state = *value;
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.global_hotkey").to_string(),
                    {
                        let record_this = this.clone();
                        let enable_this = this.clone();
                        let record_view = this.read(cx);
                        let enabled = record_view.settings.shortcuts.enabled;
                        let recording = record_view.hotkey_recording;
                        let configured = record_view.settings.shortcuts.open_window.clone();
                        let fallback = record_view
                            .hotkey
                            .as_ref()
                            .is_some_and(|hotkey| hotkey.fallback_used());
                        let actual = record_view
                            .hotkey
                            .as_ref()
                            .map(|hotkey| hotkey.actual().to_string())
                            .unwrap_or_default();
                        let active = record_view
                            .hotkey
                            .as_ref()
                            .is_some_and(|hotkey| hotkey.is_active());
                        // 一行短说明：勾选与否 → 录制中 → 接管中 → 回退 → 不可用。
                        // 长了会被弹框裁掉，宁可信短。
                        let hint = match record_view.hotkey_hint.as_ref() {
                            Some(hint) => hint.clone(),
                            None if !enabled => t!("app.hotkey_disabled_hint").to_string(),
                            None if recording => t!("app.hotkey_recording_hint").to_string(),
                            None => match record_view.pending_shell_hotkey() {
                                Some(pending) => pending,
                                None if fallback => {
                                    t!("app.hotkey_fallback", key = actual).to_string()
                                }
                                None if !configured.trim().is_empty() && !active => {
                                    t!("app.hotkey_unavailable").to_string()
                                }
                                None => t!("app.global_hotkey_hint").to_string(),
                            },
                        };
                        let label = if recording {
                            t!("app.hotkey_recording").to_string()
                        } else if configured.trim().is_empty() {
                            t!("app.hotkey_idle").to_string()
                        } else {
                            configured
                        };
                        // 没勾选时按钮不可点：注册这件事得用户自己点头。
                        let button = Button::new("hotkey-record")
                            .label(label)
                            .disabled(!enabled);
                        let button = if recording { button.primary() } else { button };
                        div()
                            .flex()
                            .flex_col()
                            .gap(rems(0.25))
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(rems(0.5))
                                    .child(
                                        Checkbox::new("set-hotkey-enabled")
                                            .checked(enabled)
                                            .label(t!("app.enabled").to_string())
                                            .on_click(move |value: &bool, window, cx| {
                                                let on = *value;
                                                enable_this.update(cx, |view, cx| {
                                                    view.set_hotkey_enabled(on, window, cx)
                                                });
                                            }),
                                    )
                                    .child(button.on_click(move |_, window, cx| {
                                        record_this.update(cx, |view, cx| {
                                            view.start_hotkey_record(window, cx)
                                        });
                                    })),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(rems(0.625))
                                    .text_color(muted)
                                    .child(hint),
                            )
                            .into_any_element()
                    },
                ))
                .child(row(
                    t!("app.number_keys").to_string(),
                    {
                        let keys_this = this.clone();
                        let keys_on = this.read(cx).settings.shortcuts.number_keys;
                        div()
                            .flex()
                            .flex_col()
                            .gap(rems(0.25))
                            .child(
                                Checkbox::new("set-number-keys")
                                    .checked(keys_on)
                                    .label(t!("app.number_keys_enable").to_string())
                                    .on_click(move |value: &bool, _window, cx| {
                                        keys_this.update(cx, |view, cx| {
                                            view.settings.shortcuts.number_keys = *value;
                                            let _ = view.settings.save();
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(rems(0.625))
                                    .text_color(muted)
                                    .child(t!("app.number_keys_hint").to_string()),
                            )
                            .into_any_element()
                    },
                ))
                .child(row(
                    t!("app.logging").to_string(),
                    Checkbox::new("set-logging")
                        .checked(logging_value)
                        .label(t!("app.log_to_file").to_string())
                        .on_click(move |value: &bool, _window, cx| {
                            logging_click.update(cx, |state, cx| {
                                *state = *value;
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.log_level").to_string(),
                    Select::new(&loglevel).small().into_any_element(),
                ))
                .child(row(
                    t!("app.log_dir").to_string(),
                    Input::new(&logdir).into_any_element(),
                ))
                .child(row(
                    t!("app.sap_section").to_string(),
                    Checkbox::new("set-uuid")
                        .checked(uuid_value)
                        .label(t!("app.uuid_mode").to_string())
                        .on_click(move |value: &bool, _window, cx| {
                            uuid_click.update(cx, |state, cx| {
                                *state = *value;
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.taskbar_group").to_string(),
                    {
                        let group_this = this.clone();
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(rems(0.5))
                            .child(
                                div()
                                    .text_size(rems(0.6875))
                                    .text_color(muted)
                                    .child(t!("app.taskbar_group_hint").to_string()),
                            )
                            .child(if !taskbar_supported {
                                div()
                                    .text_size(rems(0.6875))
                                    .text_color(muted)
                                    .child(t!("app.taskbar_group_unsupported").to_string())
                                    .into_any_element()
                            } else if taskbar_ready {
                                div()
                                    .text_size(rems(0.6875))
                                    .child(t!("app.taskbar_group_ready").to_string())
                                    .into_any_element()
                            } else {
                                Button::new("enable-taskbar-group")
                                    .label(t!("app.taskbar_group_enable").to_string())
                                    .on_click(move |_, window, cx| {
                                        group_this.update(cx, |view, cx| {
                                            view.enable_taskbar_group(window, cx);
                                        });
                                    })
                                    .into_any_element()
                            })
                            .into_any_element()
                    },
                ))
                .child(row(
                    t!("app.update_section").to_string(),
                    Checkbox::new("set-auto-check")
                        .checked(auto_check_value)
                        .label(t!("app.auto_check_update").to_string())
                        .on_click(move |value: &bool, _window, cx| {
                            auto_check_click.update(cx, |state, cx| {
                                *state = *value;
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.update_route").to_string(),
                    Select::new(&route_select).small().into_any_element(),
                ))
                .child(row(
                    t!("app.update_proxy").to_string(),
                    div()
                        .flex()
                        .flex_col()
                        .gap(rems(0.25))
                        .child(Select::new(&proxy_select).small().into_any_element())
                        .child(
                            div()
                                .text_size(rems(0.625))
                                .text_color(muted)
                                .child(t!("app.update_proxy_hint").to_string()),
                        )
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.check_update").to_string(),
                    {
                        let check_this = this.clone();
                        div()
                            .flex()
                            .items_center()
                            .gap(rems(0.5))
                            .child(
                                div()
                                    .text_size(rems(0.6875))
                                    .text_color(muted)
                                    .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                            )
                            .child(
                                Button::new("settings-check-update")
                                    .label(t!("app.check_update").to_string())
                                    .on_click(move |_, window, cx| {
                                        check_this.update(cx, |view, cx| {
                                            view.check_update(true, window, cx);
                                        });
                                    }),
                            )
                            .into_any_element()
                    },
                ))
                .child(
                    div()
                        .text_size(rems(0.6875))
                        .text_color(muted)
                        .child(t!("app.landscape_path", path = landscape_path.clone()).to_string()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(rems(0.5))
                        .pt(rems(0.75))
                        .child(
                            div()
                                .text_size(rems(0.6875))
                                .text_color(muted)
                                .child(t!("app.about_hint").to_string()),
                        )
                        .child(
                            Button::new("about-repo")
                                .small()
                                .label("GitHub")
                                .on_click(|_, _, _| {
                                    crate::platform::system::open_url(
                                        "https://github.com/revolveyao/sap-auto-logon",
                                    )
                                }),
                        )
                        .child(
                            Button::new("about-issues")
                                .small()
                                .label(t!("app.about_issues").to_string())
                                .on_click(|_, _, _| {
                                    crate::platform::system::open_url(
                                        "https://github.com/revolveyao/sap-auto-logon/issues",
                                    )
                                }),
                        ),
                )
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("settings-cancel")
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("settings-save")
                                .primary()
                                .label(t!("app.save").to_string())
                                .on_click(move |_, window, cx| {
                                    save_this.update(cx, |view, cx| view.save_settings(cx));
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    /// 检查更新：交给 `UpdateFlow`，它自己负责对话框里的进度与状态。
    fn check_update(&mut self, manual: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.update
            .update(cx, |flow, cx| flow.check(manual, window, cx));
    }

    /// 按设置里的主题档套用；「跟随系统」读窗口外观。
    fn apply_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = theme_mode(&self.settings.general.theme, window.appearance());
        gpui_kit::component::Theme::change(mode, Some(window), cx);
        let dark = matches!(mode, gpui_kit::component::ThemeMode::Dark);
        crate::platform::window::set_dark_mode(dark);

        // 任务栏会话图标是按配色画的，浅色/深色两套颜色不同。缓存里存的是换主题前的
        // 颜色，不清掉就会出现「同一个角色、一张深蓝一张浅蓝」混在一起。
        crate::platform::taskbar::clear_icon_cache();
        crate::platform::taskbar::apply_session_icons(
            &self.settings.roles,
            self.colors().palette(dark),
        );
    }

    /// 「跟随系统」时窗口外观一变就跟上；固定浅色/深色是用户的明确选择，不响应系统。
    fn follow_system_appearance(
        &mut self,
        appearance: gpui_kit::WindowAppearance,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.settings.general.theme.as_str(), "light" | "dark") {
            return;
        }
        let mode = theme_mode("", appearance);
        if gpui_kit::component::Theme::global(cx).mode == mode {
            return;
        }
        log::info!("主题跟随系统：{mode:?}");
        gpui_kit::component::Theme::change(mode, None, cx);
        crate::platform::window::set_dark_mode(matches!(
            mode,
            gpui_kit::component::ThemeMode::Dark
        ));
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        self.settings.general.log_dir = self
            .settings_logdir
            .read(cx)
            .value()
            .trim()
            .to_string();
        self.settings.general.autostart = *self.set_autostart.read(cx);
        self.settings.general.logging = *self.set_logging.read(cx);
        self.settings.sap.use_uuid = *self.set_uuid.read(cx);
        self.settings.general.auto_check_update = *self.set_auto_check.read(cx);
        if let Err(error) = crate::platform::autostart::apply(self.settings.general.autostart) {
            log::warn!("设置开机自启失败：{error}");
        }
        let _ = self.settings.save();
        self.settings_target = false;
        // 弹框关了就不再录制：否则按键会被一直吞掉，而界面上没有任何地方
        // 还显示着「正在录制」。
        self.hotkey_recording = false;
        self.hotkey_hint = None;
        self.status = t!("app.settings_saved").to_string();
        cx.notify();
    }

    /// 一键开启「组窗口」+ 窗口标题里的系统信息。
    ///
    /// 两个键都只对**新开的**会话窗口生效；而且 SAP GUI 运行时会拿内存里的旧值
    /// 回写 Appearance，所以必须先让它完全退出，否则写进去的会在它关掉时被抹掉。
    fn enable_taskbar_group(&self, window: &mut Window, cx: &mut Context<Self>) {
        if crate::platform::process::is_running("saplogon.exe")
            || crate::platform::process::is_running("sapgui.exe")
        {
            self.toast(
                t!("app.taskbar_group_need_exit").to_string(),
                NotificationType::Warning,
                window,
                cx,
            );
            return;
        }

        let mut failed: Option<String> = None;
        if !crate::platform::system::taskbar_grouped_by_system() {
            if let Err(error) = crate::platform::system::set_taskbar_grouping_grouped() {
                failed = Some(format!("TaskbarGrouping: {error}"));
            }
        }
        if failed.is_none() && !crate::platform::system::additional_title_info_enabled() {
            if let Err(error) = crate::platform::system::enable_additional_title_info() {
                failed = Some(format!("ShowAdditionalTitleInfo: {error}"));
            }
        }
        if let Some(error) = failed {
            log::warn!("开启组窗口失败：{error}");
            self.toast(
                t!("app.taskbar_group_failed").to_string(),
                NotificationType::Error,
                window,
                cx,
            );
            return;
        }

        // 回读确认：组策略可能把这个键锁死，写的时候不报错但值没变。
        let written = crate::platform::system::taskbar_grouped_by_system()
            && crate::platform::system::additional_title_info_enabled();
        let (message, kind) = if written {
            (t!("app.taskbar_group_done").to_string(), NotificationType::Success)
        } else {
            (t!("app.taskbar_group_failed").to_string(), NotificationType::Error)
        };
        self.toast(message, kind, window, cx);
    }

    fn ask_delete(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.delete_target = Some(service_id);
        self.open_delete_dialog(window, cx);
    }

    /// 删除确认：标准 Dialog，遮罩与焦点由组件接管。
    fn open_delete_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .delete_target
            .as_ref()
            .and_then(|uuid| self.landscape.as_ref()?.service(uuid))
            .map(|service| service.name.clone())
            .unwrap_or_default();
        let this = cx.entity().clone();

        window.open_dialog(cx, move |dialog, window, cx| {
            let confirm = this.clone();
            dialog
                .title(t!("app.delete_question", name = name).to_string())
                .w(dialog_width(window, 28.75))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("app.delete_hint").to_string()),
                )
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("delete-cancel")
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("delete-ok")
                                .primary()
                                .label(t!("app.delete").to_string())
                                .on_click(move |_, window, cx| {
                                    let removed =
                                        confirm.update(cx, |view, cx| view.confirm_delete(window, cx));
                                    if removed {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
    }

    /// 删除写回：同时删 `Item` 与 `Reference`，写前备份并检查 SAP Logon 是否在运行。
    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(service_uuid) = self.delete_target.clone() else {
            return false;
        };
        // 只允许删快捷方式（Reference）：基础系统是 SAP 自己的配置，误删会丢连接。
        let Some(service) = self
            .landscape
            .as_ref()
            .and_then(|landscape| landscape.service(&service_uuid))
            .cloned()
        else {
            self.status = t!("app.shortcut_gone").to_string();
            self.show_error_dialog(self.status.clone(), window, cx);
            return false;
        };
        if service.kind != ServiceKind::Reference {
            let message = t!("app.delete_reference_only").to_string();
            self.status = message.clone();
            self.show_error_dialog(message, window, cx);
            return false;
        }
        let Some(path) = crate::landscape::locate::landscape_path() else {
            self.status = t!("app.landscape_not_found").to_string();
            self.show_error_dialog(self.status.clone(), window, cx);
            return false;
        };
        if crate::landscape::write::sap_logon_running() {
            self.status = t!("app.sap_logon_running").to_string();
            self.show_error_dialog(t!("app.sap_logon_running").to_string(), window, cx);
            return false;
        }

        let result = std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|text| crate::landscape::write::remove_shortcut(&text, &service_uuid))
            .and_then(|updated| {
                crate::landscape::write::save_atomic(&path, &updated).map(|_| ())
            });

        match result {
            Ok(()) => {
                self.delete_target = None;
                self.settings.window.recent.retain(|id| id != &service_uuid);
                self.settings.window.pinned.retain(|id| id != &service_uuid);
                let _ = self.settings.save();
                self.status = t!("app.deleted_restart").to_string();
                self.toast(self.status.clone(), NotificationType::Success, window, cx);
                self.reload_data(cx);
                true
            }
            Err(error) => {
                let message = t!("app.delete_failed", error = error.to_string()).to_string();
                self.status = message.clone();
                self.show_error_dialog(message, window, cx);
                false
            }
        }
    }

    /// 删除确认弹框。
    fn begin_set_password(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {        let user = self
            .landscape
            .as_ref()
            .and_then(|landscape| landscape.service(&service_id))
            .map(|service| service.user.clone())
            .unwrap_or_default();
        self.username_input.update(cx, |state, cx| {
            state.set_value(user, window, cx);
        });
        self.password_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        self.password_target = Some(service_id);
        self.status = t!("app.set_password").to_string();
        self.open_password_dialog(window, cx);
    }

    /// 设置别名：只改本地显示名，不写回 SAP GUI 的 Landscape。
    fn begin_set_alias(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .settings
            .aliases
            .get(&service_id)
            .cloned()
            .unwrap_or_default();
        self.alias_input.update(cx, |state, cx| {
            state.set_value(current, window, cx);
        });
        self.alias_target = Some(service_id);
        let this = cx.entity().clone();
        let input = self.alias_input.clone();

        window.open_dialog(cx, move |dialog, window, cx| {
            let confirm = this.clone();
            dialog
                .title(t!("app.set_alias").to_string())
                .w(dialog_width(window, 26.25))
                .child(
                    div()
                        .pb(rems(0.625))
                        .text_size(rems(0.6875))
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("app.alias_hint").to_string()),
                )
                .child(Input::new(&input))
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("alias-cancel")
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("alias-save")
                                .primary()
                                .label(t!("app.save").to_string())
                                .on_click(move |_, window, cx| {
                                    confirm.update(cx, |view, cx| view.confirm_alias(cx));
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    fn confirm_alias(&mut self, cx: &mut Context<Self>) {
        let Some(uuid) = self.alias_target.clone() else {
            return;
        };
        let value = self.alias_input.read(cx).value().trim().to_string();
        if value.is_empty() {
            self.settings.aliases.remove(&uuid);
        } else {
            self.settings.aliases.insert(uuid, value);
        }
        let _ = self.settings.save();
        self.alias_target = None;
        cx.refresh_windows();
        cx.notify();
    }

    /// 启动进度弹框：Spinner + 说明，启动后由 login 里的定时器自动关闭。
    fn open_launching_dialog(&self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, move |dialog, window, cx| {
            // 对话框默认落在窗口高度的 1/10 处，这个框内容很少、显得贴顶，
            // 这里按窗口高度算一次垂直居中。
            let rem = window.rem_size();
            let dialog_height = rem * 7.0;
            let margin = (window.viewport_size().height - dialog_height) / 2.;
            dialog
                .title(t!("app.launching", name = name).to_string())
                .w(dialog_width(window, 22.5))
                .margin_top(margin.max(rem))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(rems(0.625))
                        .pb(rems(0.375))
                        .child(Spinner::new())
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("app.launching_hint").to_string()),
                        ),
                )
        });
    }

    /// 回车键入口。
    ///
    /// 两个凭据输入框只出现在密码弹框里，所以有 `password_target` 就当场确认提交；
    /// 否则退回「登录当前选中项」。之前这里直接调 `login`，而 `login` 发现凭据还没存
    /// 就会把弹框重开、清空刚输入的密码——表现就是按回车没反应。
    fn submit_credentials(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.password_target.is_some() {
            self.confirm_password(window, cx);
            // 只有真的提交成功才关框：账号或密码为空要留在原地让用户补。
            if self.password_target.is_none() {
                window.close_dialog(cx);
            }
        } else {
            self.login(window, cx);
        }
    }

    /// 登录当前选中的那一条。卡片与右键菜单不走这里——它们直接给 uuid。
    fn login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(service_id) = self.selected.clone() else {
            self.set_status(t!("app.select_first").to_string(), cx);
            return;
        };
        self.login_service(service_id, window, cx);
    }

    /// 按 uuid 登录：有密码直接登录，没有就弹框输入。
    ///
    /// 卡片双击和右键菜单本来就知道自己是哪一条，不该再去读「当前选中项」：
    /// 选中项有 3 秒自动清除，靠它兜底会让这类操作偶发失效，而且失败是静默的。
    fn login_service(&mut self, service_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let (service_uuid, service_name, service_user) = {
            let Some(landscape) = &self.landscape else {
                self.set_status(t!("app.landscape_not_found").to_string(), cx);
                return;
            };
            let Some(service) = landscape.service(&service_id) else {
                self.set_status(t!("app.shortcut_gone").to_string(), cx);
                return;
            };
            (
                service.uuid.clone(),
                service.name.clone(),
                service.user.clone(),
            )
        };

        match crate::core::cred::load(&crate::core::cred::target_for(&service_uuid)) {
            Some((user, password)) => {
                // sapshcut 拉起 SAP Logon 要几秒，先给一个进度弹框，约 1 秒后自动关闭。
                self.open_launching_dialog(service_name.clone(), window, cx);
                self.do_login(service_uuid, user, password, window, cx);
                cx.spawn(async move |_this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(900))
                        .await;
                    cx.update(|cx| {
                        for handle in cx.windows() {
                            handle
                                .update(cx, |_root, window, cx| {
                                    window.close_dialog(cx);
                                })
                                .ok();
                        }
                    });
                })
                .detach();
            }
            None => {
                // 没有保存密码：先弹框要密码，确认后继续登录。
                self.username_input.update(cx, |state, cx| {
                    state.set_value(service_user, window, cx);
                });
                self.password_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
                self.status = t!("app.first_login", name = service_name).to_string();
                self.password_target = Some(service_uuid);
                self.open_password_dialog(window, cx);
            }
        }
    }

    /// 密码弹框确认：保存到凭据管理器，然后继续登录。
    fn confirm_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(service_uuid) = self.password_target.clone() else {
            return;
        };
        let user = self
            .username_input
            .read(cx)
            .value()
            .to_string()
            .trim()
            .to_string();
        let password = self.password_input.read(cx).value().to_string();
        if user.is_empty() || password.is_empty() {
            self.status = t!("app.need_credentials").to_string();
            cx.notify();
            return;
        }
        let target = crate::core::cred::target_for(&service_uuid);
        if !crate::core::cred::save(&target, &user, &password) {
            self.status = t!("app.save_password_failed").to_string();
            cx.notify();
            return;
        }
        // 刚存过凭据，直接进缓存：下次启动立刻点亮，不必等后台扫描。
        if let Some(path) = crate::landscape::locate::landscape_path() {
            let mut ready: Vec<String> = self.password_ready.iter().cloned().collect();
            if !ready.contains(&service_uuid) {
                ready.push(service_uuid.clone());
            }
            crate::core::cache::save_password_ready(&path, ready);
        }
        self.password_ready.insert(service_uuid.clone());
        self.password_target = None;
        self.do_login(service_uuid, user, password, window, cx);
    }

    fn do_login(
        &mut self,
        service_uuid: String,
        user: String,
        password: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(landscape) = &self.landscape else {
            self.set_status(t!("app.landscape_not_found").to_string(), cx);
            return;
        };
        let Some(service) = landscape.service(&service_uuid) else {
            self.set_status("快捷方式已不存在".into(), cx);
            return;
        };
        let Some(base) = landscape.base_of(service) else {
            self.set_status(t!("app.base_gone").to_string(), cx);
            return;
        };
        let client = service.client.trim().to_string();
        if client.is_empty() {
            self.set_status(t!("app.no_client").to_string(), cx);
            return;
        }
        let language = if service.language.trim().is_empty() {
            self.settings.sap.default_language.clone()
        } else {
            service.language.clone()
        };
        let request = LoginRequest {
            client,
            user,
            password,
            language,
            use_uuid: self.settings.sap.use_uuid,
        };
        let args = shcut::build_args(landscape, base, &request);
        let service_name = service.name.clone();

        let Some(exe) = shcut::find_sapshcut(&self.settings.sap.sapshcut_path) else {
            self.set_status(t!("app.sapshcut_missing").to_string(), cx);
            return;
        };
        log::info!("launch: {}", shcut::masked_command(&exe, &args));
        match shcut::launch(&exe, &args) {
            Ok(()) => {
                self.remember_recent(&service_uuid);
                self.last_result.insert(service_uuid.clone(), true);
                self.status = t!("app.launched", name = service_name).to_string();
                self.toast(self.status.clone(), NotificationType::Success, window, cx);
                // SAP GUI 拉窗口要几秒，等它出现再补任务栏图标；只补这一次，不轮询。
                let dark = cx.theme().is_dark();
                let roles = self.settings.roles.clone();
                let palette = self.colors().palette(dark).clone();
                cx.spawn(async move |_this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(4000))
                        .await;
                    crate::platform::taskbar::apply_session_icons(&roles, &palette);
                })
                .detach();
            }
            Err(error) => {
                self.last_result.insert(service_uuid.clone(), false);
                self.status = t!("app.launch_failed", error = error.to_string()).to_string();
            }
        }
        cx.notify();
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let control = move |id: &'static str, area: WindowControlArea, glyph: &'static str| {
            div()
                .id(id)
                .w(rems(2.125))
                .h(rems(1.875))
                .flex()
                .items_center()
                .justify_center()
                .rounded(rems(0.375))
                .text_size(rems(0.8125))
                .text_color(muted)
                .hover(|style| style.bg(muted.opacity(0.12)))
                .window_control_area(area)
                .occlude()
                .child(glyph)
        };
        // 工具栏按钮走标准 Button（ghost 变体）；窗口控制按钮必须自绘才能挂
        // window_control_area，那两个保持手写。
        let tool = move |id: &'static str, glyph: &'static str| {
            Button::new(id).ghost().small().label(glyph)
        };

        // 顶栏是浮层：不占布局，左半透明可拖，右半是工具与窗口按钮。
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(rems(TITLE_BAR))
            .flex()
            .items_center()
            .px(rems(0.5))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .occlude()
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(
                tool("new-shortcut", "+").on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.begin_new_shortcut(window, cx);
                    },
                )),
            )
            .child(
                tool("open-theme", "🎨").on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.open_theme_dialog(window, cx);
                    },
                )),
            )
            .child(
                tool("open-settings", "⚙").on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.open_settings(window, cx);
                    },
                )),
            )
            .child(
                // 分隔线固定一设备像素：放大字号时它不该跟着变粗。
                div()
                    .w(px(1.))
                    .h(rems(1.125))
                    .mx(rems(0.375))
                    .bg(border),
            )
            .child(control("win-min", WindowControlArea::Min, "–"))
            .child(control("win-max", WindowControlArea::Max, "□"))
            .child(
                // 关闭不退出进程：收进任务栏（托盘里仍可恢复），退出走托盘菜单。
                div()
                    .id("win-close")
                    .w(rems(2.125))
                    .h(rems(1.875))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(rems(0.375))
                    .text_size(rems(0.8125))
                    .text_color(muted)
                    .hover(move |style| style.bg(muted.opacity(0.12)))
                    .occlude()
                    .on_click(cx.listener(|_this, _: &ClickEvent, _window, _cx| {
                        // 收进托盘：ShowWindow(SW_HIDE)，任务栏也一起消失。
                        crate::platform::window::hide();
                    }))
                    .child("✕"),
            )
            .child(div().w(rems(0.25)))
    }

    fn begin_new_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let last_base = self.settings.sap.last_base_service.clone();
        let default_language = self.settings.sap.default_language.clone();

        // 先把选项与默认值算齐，结束对 landscape 的借用，后面要改 self。
        let (folders, bases, work_dir) = {
            let Some(landscape) = &self.landscape else {
                self.show_error_dialog(t!("app.landscape_not_found").to_string(), window, cx);
                return;
            };
            // 倒序：配置里越晚出现的是越新添加的，排在最前面方便找。
            let mut folders = folder_options(landscape);
            folders.reverse();
            // 工作区允许把条目直接挂在根下（SAP 自己就这么存），所以永远留一个「顶层」：
            // 一条文件夹都没有的 Landscape 不该让新建按钮点了毫无反应。
            folders.push((String::new(), t!("app.root_folder").to_string()));
            let mut bases: Vec<(String, String, String, String)> = landscape
                .services
                .iter()
                .filter(|service| service.kind == ServiceKind::SapGui)
                .map(|service| {
                    (
                        service.uuid.clone(),
                        format!("{} ({})", service.name, service.systemid),
                        service.name.clone(),
                        service.user.clone(),
                    )
                })
                .collect();
            bases.reverse();
            let work_dir = landscape
                .services
                .iter()
                .find(|service| service.kind == ServiceKind::Reference && !service.work_dir.is_empty())
                .map(|service| service.work_dir.clone())
                .unwrap_or_default();
            (folders, bases, work_dir)
        };

        // 没有基础系统的 Landscape 建不出快捷方式：说清原因，别让按钮看起来像坏了。
        if bases.is_empty() {
            self.show_error_dialog(t!("app.no_base").to_string(), window, cx);
            return;
        }

        let base_index = bases
            .iter()
            .position(|(uuid, _, _, _)| uuid == &last_base)
            .unwrap_or(0);
        let (base_uuid, _, base_name, base_user) = bases[base_index].clone();
        let base_label = bases[base_index].1.clone();

        self.new_folder_map = folders
            .iter()
            .map(|(uuid, label)| (label.clone(), uuid.clone()))
            .collect();
        self.new_base_map = bases
            .iter()
            .map(|(uuid, label, _, _)| (label.clone(), uuid.clone()))
            .collect();

        let folder_items: Vec<String> = folders.iter().map(|(_, label)| label.clone()).collect();
        let base_items: Vec<String> = bases.iter().map(|(_, label, _, _)| label.clone()).collect();

        self.creating = Some(NewShortcut {
            folder_id: folders[0].0.clone(),
            base_id: base_uuid.clone(),
        });
        self.new_base_name = base_name.clone();
        self.auto_name = base_name.clone();

        // 选项随 landscape 变化，所以每次打开都重建 SelectState 并重新订阅。
        self.new_folder_select = cx.new(|cx| {
            SelectState::new(folder_items, Some(IndexPath::default()), window, cx)
        });
        self.new_base_select = cx.new(|cx| {
            SelectState::new(base_items, Some(IndexPath::default()), window, cx)
        });

        let folder_select = self.new_folder_select.clone();
        cx.subscribe_in(
            &folder_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    let picked = this
                        .new_folder_map
                        .iter()
                        .find(|(label, _)| label == value)
                        .map(|(_, uuid)| uuid.clone());
                    if let (Some(uuid), Some(creating)) = (picked, this.creating.as_mut()) {
                        creating.folder_id = uuid;
                    }
                    cx.notify();
                }
            },
        )
        .detach();

        let base_select = self.new_base_select.clone();
        cx.subscribe_in(
            &base_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    let picked = this
                        .new_base_map
                        .iter()
                        .find(|(label, _)| label == value)
                        .map(|(_, uuid)| uuid.clone());
                    if let Some(uuid) = picked {
                        if let Some(name) = this
                            .landscape
                            .as_ref()
                            .and_then(|landscape| landscape.service(&uuid))
                            .map(|service| service.name.clone())
                        {
                            this.new_base_name = name;
                        }
                        if let Some(creating) = this.creating.as_mut() {
                            creating.base_id = uuid;
                        }
                        this.refresh_new_name(window, cx);
                    }
                    cx.notify();
                }
            },
        )
        .detach();

        let _ = base_label;
        self.new_name.update(cx, |state, cx| {
            state.set_value(base_name, window, cx);
        });
        self.new_client.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        self.new_user.update(cx, |state, cx| {
            state.set_value(base_user, window, cx);
        });
        self.new_language_code = default_language.clone();
        self.new_language.update(cx, |state, cx| {
            state.set_value(default_language.clone(), window, cx);
        });
        // 语言下拉：按当前界面语言重建选项（名称要国际化），并选中默认语言。
        let locale_en = rust_i18n::locale().to_string().starts_with("en");
        let language_options = language_options(locale_en);
        let default_language_index = language_options
            .iter()
            .position(|option| option.starts_with(&default_language))
            .unwrap_or(0);
        self.new_language_select = cx.new(|cx| {
            SelectState::new(
                language_options,
                Some(IndexPath::new(default_language_index)),
                window,
                cx,
            )
        });
        let language_select = self.new_language_select.clone();
        cx.subscribe_in(
            &language_select,
            window,
            |this, _state, event: &SelectEvent<Vec<String>>, window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    let code = value.split(' ').next().unwrap_or_default().to_string();
                    this.new_language_code = code.clone();
                    this.new_language.update(cx, |state, cx| {
                        state.set_value(code, window, cx);
                    });
                    this.refresh_new_name(window, cx);
                    cx.notify();
                }
            },
        )
        .detach();
        self.new_workdir.update(cx, |state, cx| {
            state.set_value(work_dir, window, cx);
        });
        // 打开时就把基础系统 + 语言拼进标题，用户之后改哪项都会重算。
        self.refresh_new_name(window, cx);
        self.new_reuse.update(cx, |value, cx| {
            *value = true;
            cx.notify();
        });
        self.new_winmax = true;
        self.new_trace = "无跟踪".into();
        self.status = t!("app.new_shortcut").to_string();
        self.open_new_dialog(window, cx);
    }

    /// 新建快捷方式：标准 Dialog，下拉用 Select。
    /// 失败提示：用 Dialog 而不是只写状态栏，状态栏在弹框后面看不明显。
    fn show_error_dialog(&self, message: String, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, move |dialog, window, cx| {
            dialog
                .title(t!("app.error_title").to_string())
                .w(dialog_width(window, 26.25))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .child(message.clone()),
                )
                .footer(
                    Button::new("error-ok")
                        .primary()
                        .label(t!("app.ok").to_string())
                        .on_click(|_, window, cx| {
                            window.close_dialog(cx);
                        }),
                )
        });
    }

    /// 操作反馈：窗口右上角浮出几秒自动消失，不占布局。
    fn toast(
        &self,
        message: String,
        kind: NotificationType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.push_notification((kind, message), cx);
    }

    /// 标题自动拼接：`基础系统_客户端_语言`。用户手动改过标题就不再覆盖。
    /// 选工作目录：后台线程弹系统对话框，主线程每 100ms 轮询结果。
    /// 不能在回调里同步等待——会触发 gpui 的 App 借用冲突直接 panic。
    fn pick_workdir(&mut self, edit: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.folder_picker_rx.is_some() {
            return;
        }
        self.folder_picker_rx = Some(crate::platform::folder_picker::pick_folder_async(
            "选择工作目录",
        ));
        self.folder_picker_edit = edit;
        let this = cx.entity().clone();
        cx.spawn_in(window, async move |_weak_view, cx| loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(100))
                .await;
            let done = cx
                .update(|window, cx| {
                    let mut done = false;
                    let _ = this.update(cx, |view, cx| {
                        let Some(rx) = &view.folder_picker_rx else {
                            done = true;
                            return;
                        };
                        match rx.try_recv() {
                            Ok(picked) => {
                                view.folder_picker_rx = None;
                                if let Some(path) = picked {
                                    let input = if view.folder_picker_edit {
                                        view.edit_workdir.clone()
                                    } else {
                                        view.new_workdir.clone()
                                    };
                                    input.update(cx, |state, cx| {
                                        state.set_value(path, window, cx);
                                    });
                                }
                                cx.notify();
                                done = true;
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {}
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                view.folder_picker_rx = None;
                                done = true;
                            }
                        }
                    });
                    done
                })
                .unwrap_or(true);
            if done {
                break;
            }
        })
        .detach();
    }

    fn refresh_new_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.new_name.read(cx).value().to_string();
        if !current.is_empty() && current != self.auto_name {
            return;
        }
        let client = self.new_client.read(cx).value().trim().to_string();
        let language = self.new_language.read(cx).value().trim().to_string();
        let mut parts = vec![self.new_base_name.clone()];
        if !client.is_empty() {
            parts.push(client);
        }
        if !language.is_empty() {
            parts.push(language);
        }
        let next = parts.join("_");
        if next == current {
            return;
        }
        self.auto_name = next.clone();
        self.new_name.update(cx, |state, cx| {
            state.set_value(next, window, cx);
        });
    }

    fn open_new_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().clone();
        let name = self.new_name.clone();
        let client = self.new_client.clone();
        let user = self.new_user.clone();
        let workdir = self.new_workdir.clone();
        let folder_select = self.new_folder_select.clone();
        let base_select = self.new_base_select.clone();
        let trace_select = self.new_trace_select.clone();
        let winmax_select = self.new_winmax_select.clone();
        let language_select = self.new_language_select.clone();
        let reuse = self.new_reuse.clone();
        let muted = cx.theme().muted_foreground;

        window.open_dialog(cx, move |dialog, window, cx| {
            let confirm = this.clone();
            let reuse_value = *reuse.read(cx);
            let reuse_click = reuse.clone();
            let row = |label: String, content: AnyElement| {
                div()
                    .flex()
                    .items_center()
                    .gap(rems(0.625))
                    .pb(rems(0.625))
                    .child(
                        div()
                            .w(rems(4.5))
                            .text_xs()
                            .text_color(muted)
                            .child(label),
                    )
                    .child(div().flex_1().child(content))
            };

            dialog
                .title(t!("app.new_shortcut").to_string())
                .w(dialog_width(window, 35.0))
                .child(row(
                    t!("app.folder").to_string(),
                    Select::new(&folder_select).small().into_any_element(),
                ))
                .child(row(
                    t!("app.base_system").to_string(),
                    Select::new(&base_select).small().into_any_element(),
                ))
                .child(row(
                    t!("app.client").to_string(),
                    Input::new(&client).into_any_element(),
                ))
                .child(row(
                    t!("app.name").to_string(),
                    Input::new(&name).into_any_element(),
                ))
                .child(row(
                    t!("app.user").to_string(),
                    Input::new(&user).into_any_element(),
                ))
                .child(row(
                    t!("app.language").to_string(),
                    Select::new(&language_select).small().into_any_element(),
                ))
                .child(row(
                    t!("app.work_dir").to_string(),
                    {
                        let pick_this = this.clone();
                        div()
                            .flex()
                            .gap(rems(0.5))
                            .child(div().flex_1().child(Input::new(&workdir)))
                            .child(
                                Button::new("pick-new-workdir")
                                    .label("📁")
                                    .on_click(move |_, window, cx| {
                                        pick_this.update(cx, |view, cx| {
                                            view.pick_workdir(false, window, cx);
                                        });
                                    }),
                            )
                            .into_any_element()
                    },
                ))
                .child(row(
                    t!("app.connection").to_string(),
                    Checkbox::new("new-reuse")
                        .checked(reuse_value)
                        .label(t!("app.reuse").to_string())
                        .on_click(move |checked: &bool, _window, cx| {
                            reuse_click.update(cx, |value, cx| {
                                *value = *checked;
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                ))
                .child(row(
                    t!("app.trace_level").to_string(),
                    Select::new(&trace_select).small().into_any_element(),
                ))
                .child(row(
                    t!("app.window_size").to_string(),
                    Select::new(&winmax_select).small().into_any_element(),
                ))
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("new-cancel")
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("new-save")
                                .primary()
                                .label(t!("app.save").to_string())
                                .on_click(move |_, window, cx| {
                                    // 失败（客户端为空 / SAP GUI 在跑 / 写文件失败）时保留弹框，
                                    // 让用户看到状态栏的原因。
                                    let saved = confirm
                                        .update(cx, |view, cx| view.confirm_new_shortcut(window, cx));
                                    if saved {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
    }

    /// 空状态：一条快捷方式都没有时引导用户新建。
    fn empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(rems(0.625))
            .py(rems(5.0))
            .w_full()
            .child(
                Icon::new(IconName::Plus)
                    .size_8()
                    .text_color(muted),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(t!("app.empty_title").to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(t!("app.empty_hint").to_string()),
            )
            .child(
                Button::new("empty-new-shortcut")
                    .primary()
                    .label(t!("app.new_shortcut").to_string())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.begin_new_shortcut(window, cx);
                    })),
            )
    }

    fn cards_panel(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        // 顶栏浮层不占布局，所以内容从窗口顶端开始，靠 padding 让开按钮。
        let mut content = div()
            .flex()
            .flex_col()
            .gap(rems(0.125))
            .pt(rems(0.125))
            .px(rems(0.875))
            .pb(rems(2.5))
            .w_full();

        if let Some(landscape) = &self.landscape {
            // 一条快捷方式都没有：直接给空状态，别让用户对着空白发呆。
            if !landscape
                .services
                .iter()
                .any(|service| service.is_shortcut())
            {
                return div()
                    .id("cards")
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .child(content.child(self.empty_state(cx)));
            }

            // 最近登录 = 固定项 + 最近记录（去重、跳过已不存在的）
            let mut recent_ids: Vec<String> = Vec::new();
            for id in self
                .settings
                .window
                .pinned
                .iter()
                .chain(self.settings.window.recent.iter())
            {
                if !recent_ids.contains(id) && landscape.service(id).is_some() {
                    recent_ids.push(id.clone());
                }
            }
            // 固定项 → 卡片上的数字序号（1-9 直连）。放在这里统一算一次：
            // 卡片区那几处渲染与按键登录必须用同一份映射，否则号码会错位。
            let pin_numbers = self.pin_numbers();
            if !recent_ids.is_empty() {
                let title = if pin_numbers.is_empty() {
                    t!("app.recent").to_string()
                } else {
                    // 有固定项时把玩法写在标题上：卡片角落那个数字不解释没人看得懂。
                    t!("app.recent_numbered").to_string()
                };
                content = content
                    .child(section_title(&title, muted))
                    .child(card_grid(
                        recent_ids
                            .iter()
                            .filter_map(|id| landscape.service(id))
                            // 只展示快捷方式：工作区里直接挂的基础系统与未配置的
                            // 裸 Reference 都不是可登录的快捷方式。
                            .filter(|service| service.is_shortcut())
                            .map(|service| {
                                self.shortcut_card(
                                    service,
                                    landscape,
                                    true,
                                    pin_numbers.get(&service.uuid).copied(),
                                    cx,
                                )
                            })
                            .collect(),
                    ));
            }

            for group in card_groups(landscape) {
                content = content
                    .child(section_title(&group.name, muted))
                    .child(card_grid(
                        group
                            .entries
                            .iter()
                            .filter_map(|id| landscape.service(id))
                            // 只展示快捷方式：工作区里直接挂的基础系统与未配置的
                            // 裸 Reference 都不是可登录的快捷方式。
                            .filter(|service| service.is_shortcut())
                            .map(|service| {
                                self.shortcut_card(
                                    service,
                                    landscape,
                                    false,
                                    pin_numbers.get(&service.uuid).copied(),
                                    cx,
                                )
                            })
                            .collect(),
                    ));
            }
        }

        div()
            .id("cards")
            .flex_1()
            .h_full()
            .min_w_0()
            .overflow_y_scroll()
            .child(content)
    }

    /// `pin_number`：固定项的序号（1 起）。`None` = 不是固定项，或数字键功能关着。
    fn shortcut_card(
        &self,
        service: &Service,
        landscape: &Landscape,
        in_recent: bool,
        pin_number: Option<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.selected.as_deref() == Some(service.uuid.as_str());
        // 卡片里的次要文字也跟着主题走，不再吃 gpui-kit 的语义色。
        let muted: Hsla = self
            .colors()
            .palette(cx.theme().is_dark())
            .card_palette()
            .muted_foreground
            .into();

        let base = landscape.base_of(service);
        let sid = base.map(|base| base.systemid.clone()).unwrap_or_default();
        let server = base
            .map(|base| landscape.server_label(base))
            .unwrap_or_default();
        let host = server.split(':').next().unwrap_or(&server).to_string();
        let instance = base
            .map(|base| landscape.instance_label(base))
            .filter(|instance| !instance.is_empty())
            .unwrap_or_else(|| "—".into());
        let user = if service.user.is_empty() {
            "—".to_string()
        } else {
            service.user.clone()
        };
        let language = if service.language.is_empty() {
            self.settings.sap.default_language.clone()
        } else {
            service.language.clone()
        };
        let client = if service.client.trim().is_empty() {
            "—".to_string()
        } else {
            service.client.clone()
        };

        let dark = cx.theme().is_dark();
        let palette = self.colors().palette(dark);
        // 系统标识用「角色色」，客户端用「循环色」——两套各自可编辑。
        let sid_tag = palette
            .role
            .of_role(self.role_of(&sid))
            .clone();
        let client_index = self.client_colors.get(client.trim()).copied().unwrap_or(0);
        let pinned = self.settings.window.pinned.contains(&service.uuid);

        let uuid = service.uuid.clone();
        let uuid_hover = uuid.clone();
        let uuid_click = uuid.clone();
        let name = self
            .settings
            .aliases
            .get(&service.uuid)
            .cloned()
            .unwrap_or_else(|| service.name.clone());

        // 状态灯：上次结果优先，其次是「有没有保存密码」。
        let light = if let Some(ok) = self.last_result.get(&service.uuid) {
            if *ok {
                cx.theme().success
            } else {
                cx.theme().danger
            }
        } else if self.password_ready.contains(&service.uuid) {
            cx.theme().info
        } else {
            muted.opacity(0.4)
        };

        let card = div()
            .id(element_id("card", &uuid))
            .w(rems(12.5))
            .h(rems(6.0))
            .cursor_pointer()
            .flex()
            .flex_col()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.click_card(uuid_click.clone(), window, cx)
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                let target = if *hovered { Some(uuid_hover.clone()) } else { None };
                if this.hovered_card != target {
                    this.hovered_card = target;
                    cx.notify();
                }
            }))
            .child(
                Card::new(element_id("card-surface", &uuid))
                    .selected(selected)
                    .hovered(self.hovered_card.as_deref() == Some(uuid.as_str()))
                    .palette(palette.card_palette())
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(rems(0.375))
                            .child(
                                div()
                                    .w(rems(0.375))
                                    .h(rems(0.375))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(light),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .child(name),
                            )
                            // 固定项的序号：在主窗口里按这个数字键就直接登录它。
                            // 与「最近登录」的顺序同源（见 `pin_numbers`）。
                            // 中性色而不走循环色：客户端号已经占用了那套颜色。
                            .child(match pin_number {
                                Some(number) => div()
                                    .h(rems(0.9375))
                                    .px(rems(0.3125))
                                    .flex_shrink_0()
                                    .rounded(rems(0.25))
                                    .bg(muted.opacity(0.16))
                                    .text_size(rems(0.59375))
                                    .flex()
                                    .items_center()
                                    .child(number.to_string())
                                    .into_any_element(),
                                None => div().into_any_element(),
                            })
                            .child(if pinned {
                                Icon::new(IconName::Star)
                                    .size_3()
                                    .text_color(muted)
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(rems(0.625))
                            .text_color(muted)
                            .child(format!("{language} · {instance} · {host}")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(rems(0.375))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(rems(0.625))
                                    .text_color(muted)
                                    .child(user),
                            )
                            .child(soft_tag(sid.clone(), &sid_tag))
                            .child(soft_tag_cycle(client.clone(), client_index, palette)),
                    ),
            );

        // 右键菜单：最近区与分组区的「删除」语义不同。
        let pinned = self.settings.window.pinned.contains(&service.uuid);
        let banned = self.settings.no_recent.iter().any(|id| id == &service.uuid);
        let this = cx.entity().clone();
        let uuid_menu = uuid.clone();
        card.context_menu(move |menu, _window, _cx| {
            if in_recent {
                let login_this = this.clone();
                let password_this = this.clone();
                let show_this = this.clone();
                let edit_this = this.clone();
                let alias_this = this.clone();
                let pin_this = this.clone();
                let ban_this = this.clone();
                let up_this = this.clone();
                let down_this = this.clone();
                let recent_this = this.clone();
                let uuid_password = uuid_menu.clone();
                let uuid_show = uuid_menu.clone();
                let uuid_edit = uuid_menu.clone();
                let uuid_alias = uuid_menu.clone();
                let uuid_role = sid.clone();
                                let role_this = this.clone();
                let uuid_pin = uuid_menu.clone();
                let uuid_ban = uuid_menu.clone();
                let uuid_up = uuid_menu.clone();
                let uuid_down = uuid_menu.clone();
                let uuid_recent = uuid_menu.clone();

                let uuid_login = uuid_menu.clone();
                menu.item(
                    PopupMenuItem::new(t!("app.login").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_login.clone();
                        let service = uuid.clone();
                        login_this.update(cx, |view, cx| {
                            view.select(uuid, window, cx);
                            view.login_service(service, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.set_password_menu").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_password.clone();
                        password_this.update(cx, |view, cx| {
                            view.begin_set_password(uuid, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.show_password").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_show.clone();
                        show_this.update(cx, |view, cx| {
                            view.show_saved_password(uuid, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.edit_params").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_edit.clone();
                        edit_this.update(cx, |view, cx| {
                            view.begin_edit(uuid, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.set_role").to_string()).on_click(move |_, window, cx| {
                        let key = uuid_role.clone();
                        role_this.update(cx, |view, cx| {
                            view.begin_set_role(key, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.set_alias").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_alias.clone();
                        alias_this.update(cx, |view, cx| {
                            view.begin_set_alias(uuid, window, cx);
                        });
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(if pinned { t!("app.unpin").to_string() } else { t!("app.pin").to_string() }).on_click(
                        move |_, _window, cx| {
                            pin_this.update(cx, |view, cx| {
                                view.toggle_pin(&uuid_pin);
                                cx.notify();
                            });
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(if banned { t!("app.show_recent").to_string() } else { t!("app.hide_recent").to_string() }).on_click(
                        move |_, _window, cx| {
                            ban_this.update(cx, |view, cx| {
                                view.toggle_recent_ban(&uuid_ban);
                                cx.notify();
                            });
                        },
                    ),
                )
                .separator()
                .item(PopupMenuItem::new(t!("app.move_up").to_string()).on_click(move |_, _window, cx| {
                    up_this.update(cx, |view, cx| {
                        view.move_recent(&uuid_up, -1);
                        cx.notify();
                    });
                }))
                .item(PopupMenuItem::new(t!("app.move_down").to_string()).on_click(move |_, _window, cx| {
                    down_this.update(cx, |view, cx| {
                        view.move_recent(&uuid_down, 1);
                        cx.notify();
                    });
                }))
                .separator()
                .item(
                    PopupMenuItem::new(t!("app.remove_recent").to_string()).on_click(move |_, _window, cx| {
                        recent_this.update(cx, |view, cx| {
                            view.remove_recent(&uuid_recent);
                            cx.notify();
                        });
                    }),
                )
            } else {
                let login_this = this.clone();
                let alias_this = this.clone();
                let password_this = this.clone();
                let show_this = this.clone();
                let edit_this = this.clone();
                let pin_this = this.clone();
                let ban_this = this.clone();
                let delete_this = this.clone();
                let uuid_password = uuid_menu.clone();
                let uuid_show = uuid_menu.clone();
                let uuid_alias = uuid_menu.clone();
                let uuid_role = sid.clone();
                                let role_this = this.clone();
                let uuid_edit = uuid_menu.clone();
                let uuid_pin = uuid_menu.clone();
                let uuid_ban = uuid_menu.clone();
                let uuid_delete = uuid_menu.clone();

                let uuid_login = uuid_menu.clone();
                menu.item(
                    PopupMenuItem::new(t!("app.login").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_login.clone();
                        let service = uuid.clone();
                        login_this.update(cx, |view, cx| {
                            view.select(uuid, window, cx);
                            view.login_service(service, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.set_password_menu").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_password.clone();
                        password_this.update(cx, |view, cx| {
                            view.begin_set_password(uuid, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.show_password").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_show.clone();
                        show_this.update(cx, |view, cx| {
                            view.show_saved_password(uuid, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.edit_params").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_edit.clone();
                        edit_this.update(cx, |view, cx| {
                            view.begin_edit(uuid, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.set_role").to_string()).on_click(move |_, window, cx| {
                        let key = uuid_role.clone();
                        role_this.update(cx, |view, cx| {
                            view.begin_set_role(key, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("app.set_alias").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_alias.clone();
                        alias_this.update(cx, |view, cx| {
                            view.begin_set_alias(uuid, window, cx);
                        });
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(if pinned { t!("app.unpin").to_string() } else { t!("app.pin").to_string() }).on_click(
                        move |_, _window, cx| {
                            pin_this.update(cx, |view, cx| {
                                view.toggle_pin(&uuid_pin);
                                cx.notify();
                            });
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(if banned { t!("app.show_recent").to_string() } else { t!("app.hide_recent").to_string() }).on_click(
                        move |_, _window, cx| {
                            ban_this.update(cx, |view, cx| {
                                view.toggle_recent_ban(&uuid_ban);
                                cx.notify();
                            });
                        },
                    ),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("app.delete").to_string()).on_click(move |_, window, cx| {
                        let uuid = uuid_delete.clone();
                        delete_this.update(cx, |view, cx| {
                            view.ask_delete(uuid, window, cx);
                        });
                    }),
                )
            }
        })
        .into_any_element()
    }

    /// 首次登录的密码框：标准 Dialog，遮罩、焦点与 Esc 关闭都由组件接管。
    fn open_password_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .password_target
            .as_ref()
            .and_then(|uuid| self.landscape.as_ref()?.service(uuid))
            .map(|service| service.name.clone())
            .unwrap_or_default();
        let this = cx.entity().clone();
        let username_input = self.username_input.clone();
        let password_input = self.password_input.clone();

        window.open_dialog(cx, move |dialog, window, cx| {
            let confirm = this.clone();
            dialog
                .title(name.clone())
                .w(dialog_width(window, 26.25))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("app.first_login_hint").to_string()),
                )
                .child(div().mt(rems(0.5)).child(Input::new(&username_input)))
                .child(div().mt(rems(0.5)).child(Input::new(&password_input).mask_toggle()))
                .footer(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(rems(0.5))
                        .child(
                            Button::new("password-cancel")
                                .label(t!("app.cancel").to_string())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("password-ok")
                                .primary()
                                .label(t!("app.login").to_string())
                                .on_click(move |_, window, cx| {
                                    confirm.update(cx, |view, cx| {
                                        view.confirm_password(window, cx);
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }
}

/// 语言下拉选项：代码 名称，名称随界面语言切换（T002 的 LAISO 代码 + T002T 名称）。
fn language_options(locale_en: bool) -> Vec<String> {
    const NAMES: [(&str, &str, &str); 20] = [
        ("ZH", "中文", "Chinese"),
        ("EN", "英语", "English"),
        ("DE", "德语", "German"),
        ("FR", "法语", "French"),
        ("JA", "日语", "Japanese"),
        ("KO", "韩语", "Korean"),
        ("RU", "俄语", "Russian"),
        ("ES", "西班牙语", "Spanish"),
        ("PT", "葡萄牙语", "Portuguese"),
        ("IT", "意大利语", "Italian"),
        ("NL", "荷兰语", "Dutch"),
        ("PL", "波兰语", "Polish"),
        ("TR", "土耳其语", "Turkish"),
        ("CS", "捷克语", "Czech"),
        ("HU", "匈牙利语", "Hungarian"),
        ("SV", "瑞典语", "Swedish"),
        ("DA", "丹麦语", "Danish"),
        ("FI", "芬兰语", "Finnish"),
        ("NO", "挪威语", "Norwegian"),
        ("ZF", "繁体中文", "Traditional Chinese"),
    ];
    NAMES
        .iter()
        .map(|(code, zh, en)| {
            let name = if locale_en { en } else { zh };
            format!("{code} {name}")
        })
        .collect()
}

fn folder_options(landscape: &Landscape) -> Vec<(String, String)> {
    fn walk(nodes: &[TreeNode], path: &str, out: &mut Vec<(String, String)>) {
        for node in nodes {
            if let TreeNode::Folder {
                uuid,
                name,
                children,
            } = node
            {
                let full = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path} / {name}")
                };
                out.push((uuid.clone(), full.clone()));
                walk(children, &full, out);
            }
        }
    }

    let mut out = Vec::new();
    walk(&landscape.tree, "", &mut out);
    out
}

struct CardGroup {
    name: String,
    entries: Vec<String>,
}

/// 卡片分组：一个文件夹里的快捷方式自成一组；子文件夹各成一组，标题带父路径。
fn card_groups(landscape: &Landscape) -> Vec<CardGroup> {
    fn walk(nodes: &[TreeNode], path: &str, out: &mut Vec<CardGroup>) {
        for node in nodes {
            let TreeNode::Folder {
                uuid: _,
                name,
                children,
            } = node
            else {
                continue;
            };
            let full = if path.is_empty() {
                name.clone()
            } else {
                format!("{path} / {name}")
            };
            let entries: Vec<String> = children
                .iter()
                .filter_map(|child| match child {
                    TreeNode::Entry { service_id, .. } => Some(service_id.clone()),
                    TreeNode::Folder { .. } => None,
                })
                .collect();
            if !entries.is_empty() {
                out.push(CardGroup {
                    name: full.clone(),
                    entries,
                });
            }
            walk(children, &full, out);
        }
    }

    // 顶层直接挂的条目（没有文件夹）也要显示：SAP 允许把快捷方式直接放在 Workspace 下，
    // 只遍历文件夹的话，这种布局会一张卡都不显示。
    let loose: Vec<String> = landscape
        .tree
        .iter()
        .filter_map(|node| match node {
            TreeNode::Entry { service_id, .. } => Some(service_id.clone()),
            TreeNode::Folder { .. } => None,
        })
        .collect();

    let mut out = Vec::new();
    if !loose.is_empty() {
        out.push(CardGroup {
            name: "未分类".to_string(),
            entries: loose,
        });
    }
    walk(&landscape.tree, "", &mut out);
    out
}

/// 把一套配色摊平成一维槽位表，供对话框批量创建/回填选择器：
/// 每模式 6 组循环色 ×(底/字) + 4 角色 ×(底/字) + 卡片 7 色 + 窗口底色 = 28 个，
/// 浅色 28 个在前，深色 28 个在后。
fn color_slots(colors: &crate::core::colors::Colors) -> Vec<String> {
    let mut out = Vec::with_capacity(56);
    for palette in [&colors.light, &colors.dark] {
        for index in 0..6 {
            let tag = palette.cycle_at(index);
            out.push(tag.bg.clone());
            out.push(tag.fg.clone());
        }
        for tag in palette.role.all() {
            out.push(tag.bg.clone());
            out.push(tag.fg.clone());
        }
        let card = &palette.card;
        out.push(card.background.clone());
        out.push(card.border.clone());
        out.push(card.hover.clone());
        out.push(card.selected_background.clone());
        out.push(card.selected_border.clone());
        out.push(card.foreground.clone());
        out.push(card.muted_foreground.clone());
        out.push(palette.shell.clone());
    }
    out
}

/// 让对话框里的选择器与名称框跟上「正在编辑的主题」。
/// 新建 / 导入 / 删除 / 应用之后都调它，免得留在框里的还是上一套的值。
fn sync_theme_editor(
    this: &gpui_kit::Entity<RootView>,
    pickers: &[gpui_kit::Entity<gpui_kit::component::color_picker::ColorPickerState>],
    editing: &gpui_kit::Entity<String>,
    name_state: &gpui_kit::Entity<InputState>,
    hue_state: &gpui_kit::Entity<gpui_kit::component::color_picker::ColorPickerState>,
    window: &mut Window,
    cx: &mut App,
) {
    let id = this.read(cx).book.current_id().to_string();
    let Some(theme) = this.read(cx).book.find(&id).cloned() else {
        return;
    };
    let colors = theme.colors;
    let name = theme.name;
    for (index, hex) in color_slots(&colors).iter().enumerate() {
        if let Some(picker) = pickers.get(index) {
            let color: gpui_kit::Hsla = crate::core::colors::rgba(hex).into();
            picker.update(cx, |state, cx| state.set_value(color, window, cx));
        }
    }
    name_state.update(cx, |state, cx| state.set_value(name, window, cx));
    let base_hex = colors
        .derive_base
        .clone()
        .unwrap_or_else(|| colors.light.card.selected_background.clone());
    let base_color: gpui_kit::Hsla = crate::core::colors::rgba(&base_hex).into();
    hue_state.update(cx, |state, cx| state.set_value(base_color, window, cx));
    editing.update(cx, |slot, cx| {
        *slot = id;
        cx.notify();
    });
    this.update(cx, |_, cx| cx.notify());
}

/// 从选择器里读回整套配色；某个槽没选过就保留原值。
///
/// 每种模式 22 个槽：6 组循环色 ×(底/字) + 4 个角色色 ×(底/字) + 卡片底 + 窗口底。
fn colors_from_pickers(
    pickers: &[Entity<gpui_kit::component::color_picker::ColorPickerState>],
    previous: &crate::core::colors::Colors,
    cx: &App,
) -> crate::core::colors::Colors {
    const PER_MODE: usize = 28;
    let palette = |base: usize, old: &crate::core::colors::Palette| {
        let hex = |index: usize, fallback: &str| {
            pickers
                .get(base + index)
                .and_then(|state| state.read(cx).value())
                .map(crate::core::colors::to_hex)
                .unwrap_or_else(|| fallback.to_string())
        };
        let mut cycle = Vec::with_capacity(6);
        for index in 0..6 {
            let tag = old.cycle_at(index);
            cycle.push(crate::core::colors::TagColor {
                bg: hex(index * 2, &tag.bg),
                fg: hex(index * 2 + 1, &tag.fg),
            });
        }
        let role = |offset: usize, tag: &crate::core::colors::TagColor| {
            crate::core::colors::TagColor {
                bg: hex(12 + offset * 2, &tag.bg),
                fg: hex(13 + offset * 2, &tag.fg),
            }
        };
        let card = &old.card;
        crate::core::colors::Palette {
            cycle,
            role: crate::core::colors::RoleColors {
                dev: role(0, &old.role.dev),
                qas: role(1, &old.role.qas),
                prd: role(2, &old.role.prd),
                other: role(3, &old.role.other),
            },
            card: crate::core::colors::CardColors {
                background: hex(20, &card.background),
                border: hex(21, &card.border),
                hover: hex(22, &card.hover),
                selected_background: hex(23, &card.selected_background),
                selected_border: hex(24, &card.selected_border),
                foreground: hex(25, &card.foreground),
                muted_foreground: hex(26, &card.muted_foreground),
            },
            shell: hex(27, &old.shell),
        }
    };
    crate::core::colors::Colors {
        light: palette(0, &previous.light),
        dark: palette(PER_MODE, &previous.dark),
        derive_base: previous.derive_base.clone(),
    }
}

fn soft_tag(label: String, tag: &crate::core::colors::TagColor) -> impl IntoElement {
    let background = crate::core::colors::rgba(&tag.bg);
    let foreground = crate::core::colors::rgba(&tag.fg);
    div()
        .h(rems(0.9375))
        .px(rems(0.3125))
        .rounded(rems(0.25))
        .bg(background)
        .text_color(foreground)
        .text_size(rems(0.59375))
        .flex()
        .items_center()
        .child(label)
}

/// 客户端的徽标：按字典序循环取用 6 组循环色之一。
fn soft_tag_cycle(
    label: String,
    index: usize,
    palette: &crate::core::colors::Palette,
) -> impl IntoElement {
    soft_tag(label, palette.cycle_at(index))
}

fn section_title(name: &str, muted: Hsla) -> impl IntoElement {
    div()
        .mt(rems(1.0))
        .mb(rems(0.5))
        .px(rems(0.125))
        .child(
            Label::new(name.to_string())
                .text_size(rems(0.78125))
                .text_color(muted),
        )
}

/// 对话框宽度。`Dialog::w` 只收 `Pixels`，这里按当前 rem 折算，让它跟着基准字号缩放。
fn dialog_width(window: &Window, rem: f32) -> Pixels {
    window.rem_size() * rem
}

/// 进度文案：已下载 / 总大小，按 MB 显示。总长未知时只说已下载多少。
fn progress_text(received: u64, total: Option<u64>) -> String {
    fn mb(bytes: u64) -> String {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
    match total {
        Some(total) => t!("app.update_progress", done = mb(received), total = mb(total)).to_string(),
        None => mb(received),
    }
}

/// 设置里的材质名 → 窗口背景外观。Mica 只有 Win11 有，老系统上按不透明处理。
pub fn material_appearance(material: &str) -> gpui_kit::WindowBackgroundAppearance {
    use gpui_kit::WindowBackgroundAppearance;

    match material {
        "mica" if crate::platform::system::supports_mica() => WindowBackgroundAppearance::MicaBackdrop,
        "acrylic" => WindowBackgroundAppearance::Blurred,
        _ => WindowBackgroundAppearance::Opaque,
    }
}

/// 主题偏好 + 系统外观 → 实际档位。空串与认不出的取值一律按跟随系统处理，
/// 这样手工改坏的配置不会把界面卡在某个固定档上。
fn theme_mode(
    preference: &str,
    appearance: gpui_kit::WindowAppearance,
) -> gpui_kit::component::ThemeMode {
    use gpui_kit::WindowAppearance;
    use gpui_kit::component::ThemeMode;

    match preference {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        // macOS 的 Vibrant 档也是深色，只认 Dark 会让那边少跟一种情况。
        _ if matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ) =>
        {
            ThemeMode::Dark
        }
        _ => ThemeMode::Light,
    }
}

/// 每行固定 4 张：窗口拉宽时让卡片变宽，而不是塞进更多列。
fn card_grid(cards: Vec<AnyElement>) -> impl IntoElement {
    // 所有行左对齐，居中靠内容区的左右内边距。
    div()
        .flex()
        .flex_wrap()
        .justify_start()
        .gap(rems(0.625))
        .children(cards)
}

fn count_entries(nodes: &[TreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| match node {
            TreeNode::Folder { children, .. } => count_entries(children),
            TreeNode::Entry { .. } => 1,
        })
        .sum()
}

fn count_folders(nodes: &[TreeNode]) -> usize {
    nodes
        .iter()
        .map(|node| match node {
            TreeNode::Folder { children, .. } => 1 + count_folders(children),
            TreeNode::Entry { .. } => 0,
        })
        .sum()
}

fn load_landscape() -> Option<Landscape> {
    let path = crate::landscape::locate::landscape_path()?;
    let Some(landscape) = crate::landscape::parse::parse_file(&path) else {
        return None;
    };
    let _ = crate::core::cache::save(&path, &landscape);
    Some(landscape)
}

/// 行 id 必须由领域数据（uuid）派生，不能用下标：过滤/展开后按下标会串行。
fn element_id(prefix: &'static str, value: &str) -> ElementId {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    ElementId::from((prefix, hasher.finish()))
}

/// 把主窗口叫到前台。
///
/// 先按进程找 HWND 显示：窗口收进托盘时走的是 `ShowWindow(SW_HIDE)`，gpui 那边
/// 可能还认为它「可见」，单靠 `activate_window` 叫不回来。之后再让 gpui 重绘
/// ——`SW_SHOW` 恢复出来的窗口没有重绘过，会是一张空白。
fn show_window(cx: &mut App) {
    crate::platform::window::show();
    for handle in cx.windows() {
        let _ = handle.update(cx, |_root, window, _cx| {
            window.refresh();
            window.activate_window();
        });
    }
}

/// 从系统的 `DisabledHotkeys` 里摘掉我们加过的那一个字母。
///
/// `keep` 是这次想要的组合对应的字母：还是它就不动——禁着它，资源管理器才不会
/// 在下次启动时把 `Win+W` 又抢回去。换键、清空、或者改成别的组合时才摘。
///
/// **只摘我们自己加的**：`DisabledHotkeys` 是用户的字母集合，用户可能早就为别的
/// 原因设过别的字母；配置里记着哪个是我们加的，摘的时候照着摘。
fn release_shell_letter(settings: &mut AppSettings, keep: Option<char>) {
    let Some(stored) = settings.shortcuts.suppressed.chars().next() else {
        return;
    };
    if keep.is_some_and(|letter| letter.eq_ignore_ascii_case(&stored)) {
        return;
    }
    match crate::platform::hotkey::release_system_win_letter(stored) {
        Ok(()) => log::info!("已撤销对 Win+{} 的禁用", stored.to_ascii_uppercase()),
        Err(error) => {
            // 摘失败就别清记号：字母还在系统里禁着，下次再试一次。清了记号，
            // 我们就再也认不出那是自己加的，用户的 `Win+W` 会一直被禁下去。
            log::warn!("撤销对 Win+{stored} 的禁用失败：{error}");
            return;
        }
    }
    settings.shortcuts.suppressed.clear();
    let _ = settings.save();
}

/// 把 `Win+字母` 的字母写进系统的 `DisabledHotkeys`，并记下「这个是我们加的」。
///
/// **写入本身不生效**：资源管理器只在启动时读这个值，所以要等它重启（或重新
/// 登录）。返回是否已经写进去（值里本来就有也算——那种情况不是我们加的，
/// 也就不记在名下，将来不该由我们删）。
fn suppress_shell_letter(settings: &mut AppSettings, letter: char) -> bool {
    if settings
        .shortcuts
        .suppressed
        .chars()
        .next()
        .is_some_and(|stored| stored.eq_ignore_ascii_case(&letter))
    {
        return true;
    }
    match crate::platform::hotkey::suppress_system_win_letter(letter) {
        Ok(ours) => {
            if ours {
                settings.shortcuts.suppressed = letter.to_ascii_uppercase().to_string();
                let _ = settings.save();
            }
            true
        }
        Err(error) => {
            log::warn!("写系统的禁用列表失败：{error}");
            false
        }
    }
}

/// 按键 → 「最近登录」里的第几项（从 0 数）；不是裸数字键就返回 `None`。
///
/// 带修饰键的组合一律不算：那是别的快捷键。`Shift` 也算修饰——`Shift+1` 打出来
/// 是「!」，用户按它想表达的肯定不是「第 1 个」。
fn number_key(keystroke: &Keystroke) -> Option<usize> {
    let modifiers = keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.shift || modifiers.platform {
        return None;
    }
    let mut chars = keystroke.key.chars();
    let digit = chars.next()?.to_digit(10)?;
    // 只认单字符键名：`f1`、`num1` 这类都不该被当成序号。
    if chars.next().is_some() {
        return None;
    }
    (1..=9).contains(&digit).then(|| digit as usize - 1)
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 深色下不透明档的底色；有材质时整窗不铺底色，让云母原样透出来。
        let shell: gpui_kit::Hsla = if cx.theme().is_dark() {
            crate::core::colors::rgba(&self.colors().dark.shell).into()
        } else {
            cx.theme().sidebar
        };
        let opaque = matches!(
            material_appearance(&self.settings.general.material),
            gpui_kit::WindowBackgroundAppearance::Opaque
        );

        // 顶栏浮层不占布局，所以内容从窗口顶端开始，靠 padding 让开按钮。
        // 有材质时整窗就是云母，和记事本标题栏同一块料——再压一层半透明壳会把
        // 材质盖死：深色下那层几乎全黑，看起来就是一块黑窗。需要面色的组件自己画。
        // 不透明档必须铺色：那时交换链清屏是不透明白，不铺就漏白。
        let mut root = div().relative().size_full().flex().flex_col();
        if opaque {
            root = root.bg(shell);
        }

        let root = root
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.cards_panel(window, cx)),
            )
            .child(self.header(cx));

        // 弹框遮罩一律拦下滚轮，避免滚动穿透到卡片区。

        root
    }
}
