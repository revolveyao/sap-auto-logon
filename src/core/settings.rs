//! 界面配置，存 `%APPDATA%\SapAutoLogon\settings.toml`。
//!
//! 每个字段都带 `#[serde(default)]`：段缺了就是默认值，手工删掉一段不会让
//! 整份配置读不出来。

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::paths;

/// 配置版本：需要**一次性**改掉已保存的值时递增。
/// 1：默认窗口宽度改成「刚好一行四张卡」，旧的 `window.bounds` 会让它看起来没生效。
/// 2：默认全局快捷键改成 `Win+W`，存着旧默认值的要一起改掉。
const REVISION: u32 = 2;

/// 0.2.21 之前内置的默认快捷键。只用来认「这是老默认值」——用户自己挑的那个组合
/// 不该被版本升级改掉。
const LEGACY_OPEN_WINDOW_HOTKEY: &str = "Ctrl+Alt+L";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// `None` = 升级前写下的配置
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    pub general: General,
    pub behavior: Behavior,
    pub sap: Sap,
    pub shortcuts: Shortcuts,
    pub window: WindowState,
    /// 快捷方式别名：uuid → 显示名。只存本地，绝不写回 SAP GUI 的配置。
    /// 放顶层而不是 window 段：它不是窗口状态，清窗口位置时不该一起丢。
    #[serde(default)]
    pub aliases: HashMap<String, String>,
    /// 「禁止最近登录显示」的快捷方式 uuid：登录成功后**不**再进最近登录区。
    ///
    /// 和别名一样只存本地、按 uuid 记。用户想清空也可以直接手改这一项。
    #[serde(default)]
    pub no_recent: Vec<String>,
    /// 系统角色手动指定：系统标识（SID）→ dev/qas/prd/other。
    /// 键是 SID：同一台系统的所有快捷方式与任务栏图标共用同一个角色。
    #[serde(default)]
    pub roles: HashMap<String, String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            revision: Some(REVISION),
            general: General::default(),
            behavior: Behavior::default(),
            sap: Sap::default(),
            shortcuts: Shortcuts::default(),
            window: WindowState::default(),
            aliases: HashMap::new(),
            no_recent: Vec::new(),
            roles: HashMap::new(),
        }
    }
}

/// 窗口位置、上次登录的系统与最近登录列表：下次启动直接恢复到上次离开的地方。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    /// `[x, y, width, height]`，逻辑像素
    pub bounds: Option<[f32; 4]>,
    pub last_service: String,
    /// 最近登录过的快捷方式 uuid，最新的在前
    pub recent: Vec<String>,
    /// 固定在「最近登录」最前面的快捷方式 uuid
    pub pinned: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    /// `system` / `light` / `dark`
    pub theme: String,
    /// `mica` / `acrylic` / `opaque`
    pub material: String,
    /// 空 = 跟随系统
    pub language: String,
    pub start_minimized: bool,
    pub autostart: bool,
    pub logging: bool,
    pub log_level: String,
    /// 空 = 默认目录
    pub log_dir: String,
    /// 每次启动时检查一次新版本
    pub auto_check_update: bool,
    /// 主题库里正在使用的那套（存 id，改名不影响）
    pub theme_id: String,
    /// 更新下载线路：proxy（走加速代理，默认）/ github（直连）
    #[serde(default = "default_update_route")]
    pub update_route: String,
    /// 加速代理前缀，如 https://gh-proxy.com/
    #[serde(default = "default_update_proxy")]
    pub update_proxy: String,
}

impl Default for General {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            // Win11 之前没有 Mica：设成 mica 只会得到一块半透明的脏灰。
            material: if crate::platform::system::supports_mica() {
                "mica"
            } else {
                "opaque"
            }
            .into(),
            language: String::new(),
            start_minimized: false,
            autostart: false,
            logging: true,
            log_level: "error".into(),
            log_dir: String::new(),
            auto_check_update: true,
            theme_id: String::new(),
            update_route: default_update_route(),
            update_proxy: default_update_proxy(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Behavior {
    /// `minimize` / `exit`
    pub after_login: String,
    /// `tray` / `exit`
    pub on_close: String,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            after_login: "minimize".into(),
            on_close: "tray".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Sap {
    /// `-uuid` 实验模式：把目标系统交给 SAP GUI 自己解析，不拼 guiparm。
    pub use_uuid: bool,
    /// 空 = 自动探测
    pub sapshcut_path: String,
    pub default_language: String,
    /// 上次新建快捷方式时选的基础系统 uuid
    pub last_base_service: String,
}

impl Default for Sap {
    fn default() -> Self {
        Self {
            // 8.10 起 `-uuid` 才被 SAP GUI 接受；老版本按新规则拼会登录失败。
            use_uuid: crate::platform::system::supports_uuid_mode(),
            sapshcut_path: String::new(),
            default_language: "ZH".into(),
            last_base_service: String::new(),
        }
    }
}

/// 默认全局快捷键：`Win+W`。
///
/// 默认**不启用**（见 [`Shortcuts::enabled`]）：勾了开关才注册，也才动系统的
/// `DisabledHotkeys`。`Win+字母` 这一族由资源管理器自己注册（`Win+W` 在 Win11 上
/// 开小组件），`RegisterHotKey` 抢不过它；要接管就得把字母写进 `DisabledHotkeys`，
/// 那得等资源管理器下次启动才生效，所以不适合在第一次打开时悄悄做。
pub const DEFAULT_OPEN_WINDOW_HOTKEY: &str = "Win+W";

/// 快捷键类设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcuts {
    /// 全局快捷键总开关。默认关：第一次打开既不注册热键、也不写系统禁用列表、
    /// 更不弹提示。勾选之后才动系统。
    pub enabled: bool,
    /// 全局「打开主窗口」的组合；空 = 启用也不注册。
    ///
    /// 存的是给人看的写法（`Win+W`），解析与注册在 `platform::hotkey` 里做
    /// ——配置只负责记住用户按下的那个组合。
    pub open_window: String,
    /// 主窗口里按 1-9 直接登录「最近登录」里固定的第 N 个。
    pub number_keys: bool,
    /// 我们写进系统 `DisabledHotkeys` 的那个字母（空 = 没动过）。
    ///
    /// 只记**我们自己加的**那一个：`DisabledHotkeys` 是一个字母集合，用户可能
    /// 早就为别的原因设过别的字母。没有这个记号就分不清，而猜错的后果是删掉
    /// 用户的设置——换键或关掉这个功能时**只能摘掉自己加的那个**。
    pub suppressed: String,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            enabled: false,
            open_window: DEFAULT_OPEN_WINDOW_HOTKEY.into(),
            number_keys: true,
            suppressed: String::new(),
        }
    }
}

impl AppSettings {
    /// 界面语言：空字符串表示跟随系统，只有中英两套文案。
    pub fn locale(&self) -> &'static str {
        match self.general.language.as_str() {
            "en" => "en",
            "zh_CN" | "zh-CN" => "zh-CN",
            _ if crate::platform::system::prefers_chinese() => "zh-CN",
            _ => "en",
        }
    }

    pub fn load() -> Self {
        Self::load_from(&paths::settings_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut settings = match toml::from_str::<Self>(&text) {
            Ok(settings) => settings,
            Err(error) => {
                log::warn!("配置解析失败（{}）：{error}，本次用默认值", path.display());
                return Self::default();
            }
        };
        if settings.revision.unwrap_or(0) < REVISION {
            let from = settings.revision.unwrap_or(0);
            if from < 1 {
                // 旧版本把窗口尺寸一直存着，新默认值会被它盖掉：升级时清一次位置尺寸。
                settings.window.bounds = None;
            }
            if from < 2 && settings.shortcuts.open_window == LEGACY_OPEN_WINDOW_HOTKEY {
                // 只改「还存着老默认值」的那一份：用户自己挑过的组合不动。
                settings.shortcuts.open_window = DEFAULT_OPEN_WINDOW_HOTKEY.to_string();
            }
            settings.revision = Some(REVISION);
        }
        settings
    }

    /// 先写临时文件再改名：直接覆写时一次中断会留下半个 TOML。
    pub fn save(&self) -> anyhow::Result<()> {
        let path = paths::settings_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)?;
        let temp = path.with_extension("toml.tmp");
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, &path)?;
        Ok(())
    }
}

/// 老配置里没有这两个字段时的取值：默认走加速代理。
fn default_update_route() -> String {
    "proxy".to_string()
}

fn default_update_proxy() -> String {
    crate::services::update::PROXY_PRESETS[0].to_string()
}