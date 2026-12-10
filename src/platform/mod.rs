//! 平台相关：单实例、托盘、开机自启。

pub mod autostart;
pub mod folder_picker;
#[cfg(target_os = "windows")]
pub mod hotkey;
/// 非 Windows：全局快捷键注册不起来，但界面照常工作——按钮照录、按下去没反应
/// 由 `wait_press` 永远返回 `false` 体现。这里只求编译得过。
#[cfg(not(target_os = "windows"))]
pub mod hotkey {
    use std::time::Duration;

    use gpui_kit::Keystroke;

    pub const EVENT_WAIT: Duration = Duration::from_millis(500);
    pub const FALLBACKS: &[&str] = &[];

    pub struct Hotkey;

    impl Hotkey {
        pub fn start(_configured: &str) -> Result<Self, String> {
            Ok(Self)
        }
        pub fn update(&mut self, _configured: &str) -> Result<(), String> {
            Ok(())
        }
        pub fn is_active(&self) -> bool {
            false
        }
        pub fn is_active_value(&self, _value: &str) -> bool {
            false
        }
        pub fn fallback_used(&self) -> bool {
            false
        }
        pub fn actual(&self) -> &str {
            ""
        }
    }

    pub fn wait_press() -> bool {
        std::thread::sleep(EVENT_WAIT);
        false
    }

    /// 录制取不到组合：界面上正常的表现是「请加上 Ctrl、Alt 或 Win」。
    pub fn from_keystroke(_keystroke: &Keystroke) -> Option<String> {
        None
    }

    pub fn probe_registerable(_value: &str) -> Result<(), String> {
        Ok(())
    }

    /// 非 Windows 没有外壳快捷键可让：这类组合照常当普通组合处理。
    pub fn win_letter(_value: &str) -> Option<char> {
        None
    }

    pub fn suppress_system_win_letter(_letter: char) -> Result<bool, String> {
        Ok(false)
    }

    pub fn release_system_win_letter(_letter: char) -> Result<(), String> {
        Ok(())
    }
}
pub mod process;
pub mod single_instance;
pub mod system;
#[cfg(target_os = "windows")]
pub mod taskbar;
#[cfg(not(target_os = "windows"))]
pub mod taskbar {
    pub fn apply_session_icons(
        _roles: &std::collections::HashMap<String, String>,
        _palette: &crate::core::colors::Palette,
    ) {}
    pub fn clear_icon_cache() {}
}
pub mod tray;
pub mod window;
