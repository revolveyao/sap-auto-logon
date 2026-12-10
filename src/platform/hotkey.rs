//! 全局快捷键：在任何窗口里按下都能把主窗口叫出来。
//!
//! # 为什么用 `global-hotkey` 而不是自己调 `RegisterHotKey`
//!
//! 全局热键要挂在一个消息循环上。自己搭窗口过程时，任何一处写错（忘了
//! `UnregisterHotKey`、窗口过程返回错值、线程选错）的表现都是**热键静默失效**
//! ——按下没反应，日志里也什么都没有。这是最难查的一类问题，不值得省这个依赖。
//!
//! # 两条来自 `global-hotkey` 0.6 源码的事实（已核对，不必再猜）
//!
//! 1. `GlobalHotKeyManager::new` 在**调用它的那个线程**上建一个隐藏窗口，
//!    `WM_HOTKEY` 要靠那条线程的消息循环派发。所以它只能建在有消息循环的线程上
//!    ——对本程序就是 gpui 主线程（调用点在 `RootView::new`）；在 worker 线程上建
//!    会得到「注册成功但永远收不到事件」。
//! 2. `Pressed` 是收到 `WM_HOTKEY` 时**立刻**发出的；`Released` 由一条临时线程
//!    轮询 `GetAsyncKeyState` 后补发。所以松开事件是异步到达、顺序不保证，排空
//!    队列时必须原样跳过它，不能当成第二次触发。
//!
//! # 默认组合被占用时要有回退链
//!
//! 系统里谁都可能先占住一个组合，`RegisterHotKey` 直接失败。启动时按
//! [`FALLBACKS`] 依次试，**实际注册上的组合一定写进日志**：用户报「热键没反应」
//! 时，「到底注册的是哪一个」是第一个要确认的事。
//!
//! 用户自己在设置里录制的组合不走回退链（见 [`Hotkey::update`]）：那是他主动
//! 指定的，静默换成别的只会让他以为设置没生效。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui_kit::Keystroke;

/// 单次等待热键事件的最长时间。
///
/// **不是轮询周期**：`recv_timeout` 是在等消息，事件一到立刻返回。给一个上限
/// 只是为了让那条任务偶尔抬头看一眼视图还在不在。
pub const EVENT_WAIT: Duration = Duration::from_millis(500);

/// 配置的组合被系统里别的程序占住时依次尝试。
///
/// 第一条刻意避开常见软件（输入法切语言用 Ctrl+Space、截图用 Alt+A 之类）。
pub const FALLBACKS: &[&str] = &["Ctrl+Alt+F1", "Ctrl+Alt+S", "Ctrl+Shift+F1"];

/// 当前注册着的组合 id，0 = 没注册。
///
/// 只有它对应的 `Pressed` 才算「按下快捷键」：管理器里可能还留着别的注册
/// （改键那一刻的旧组合），而认不出的 id 一律不该触发任何动作。
static ACTIVE_ID: AtomicU32 = AtomicU32::new(0);

/// 已注册的全局快捷键。
///
/// 持有 manager 是为了让它活着：manager 一 drop，注册随之失效。
pub struct Hotkey {
    /// 不能读，但必须留——见模块头第 1 条。
    _manager: GlobalHotKeyManager,
    /// `None` = 当前没有生效的组合（配置为空、或组合全被占用）。
    registered: Option<HotKey>,
    /// 实际生效的写法。可能与配置值不同（走了回退）。
    actual: String,
    configured: String,
    fallback_used: bool,
}

impl Hotkey {
    /// 启动时按配置注册；被占用时走 [`FALLBACKS`]。
    ///
    /// 只有**管理器建不起来**才返回 `Err`。单个组合注册不上不算失败：应用照常
    /// 启动，只是暂时没有全局快捷键，用户可以在设置里换一个——那不该让程序打不开。
    pub fn start(configured: &str) -> Result<Self, String> {
        let manager = GlobalHotKeyManager::new()
            .map_err(|error| format!("无法创建全局快捷键管理器：{error}"))?;
        let configured = configured.trim().to_string();
        let mut hotkey = Self {
            _manager: manager,
            registered: None,
            actual: String::new(),
            configured: configured.clone(),
            fallback_used: false,
        };
        if configured.is_empty() {
            return Ok(hotkey);
        }

        match hotkey.try_register(&configured) {
            Ok(()) => {
                log::info!("全局快捷键已注册：`{}`", hotkey.actual);
                return Ok(hotkey);
            }
            Err(error) => log::warn!("全局快捷键 `{configured}` 注册失败（{error}），改用备用组合"),
        }

        for candidate in FALLBACKS {
            if hotkey.try_register(candidate).is_ok() {
                hotkey.fallback_used = true;
                log::warn!("全局快捷键改用备用组合 `{candidate}`");
                return Ok(hotkey);
            }
        }

        log::error!("备用组合全部被占用：本次运行没有全局快捷键");
        Ok(hotkey)
    }

    /// 换一个组合，立即生效。
    ///
    /// 与 [`Self::start`] 的差别在**注册不上时怎么办**：那里会走回退链（应用刚
    /// 启动，用户没得选）；这里如实报错并把旧组合装回去——用户是主动指定这个
    /// 组合的，静默换成别的只会让他以为设置没生效。
    pub fn update(&mut self, configured: &str) -> Result<(), String> {
        let configured = configured.trim();
        if configured.is_empty() {
            self.release();
            self.configured.clear();
            self.fallback_used = false;
            log::info!("全局快捷键已清除");
            return Ok(());
        }

        // 写法解析失败时**不动**现有注册：改坏一个文本框不该让本来能用的键失效。
        let wanted = parse_usable(configured)?;
        if self.registered == Some(wanted) {
            // 改回当前值（或只改了大小写这种等价写法）：不必动 manager。
            self.configured = configured.to_string();
            self.actual = configured.to_string();
            self.fallback_used = false;
            return Ok(());
        }

        // 先摘旧的：同一个组合重复注册通常会失败，而用户把值改回来时旧组合
        // 可能仍被判为「占用」——摘掉再注册是唯一能确保改回去也成功的方式。
        let previous = self.registered.take();
        let previous_actual = std::mem::take(&mut self.actual);
        if let Some(keys) = previous {
            let _ = self._manager.unregister(keys);
        }
        ACTIVE_ID.store(0, Ordering::Relaxed);

        match self._manager.register(wanted) {
            Ok(()) => {
                self.registered = Some(wanted);
                ACTIVE_ID.store(wanted.id(), Ordering::Relaxed);
                log::info!("全局快捷键改为 `{configured}`");
                self.actual = configured.to_string();
                self.configured = configured.to_string();
                self.fallback_used = false;
                Ok(())
            }
            Err(error) => {
                if let Some(keys) = previous {
                    match self._manager.register(keys) {
                        Ok(()) => {
                            self.registered = Some(keys);
                            self.actual = previous_actual;
                            ACTIVE_ID.store(keys.id(), Ordering::Relaxed);
                        }
                        Err(restore) => {
                            // 连旧的都装不回来。如实记下来——这种状态下按热键没反应，
                            // 而日志里必须有能解释这件事的一行。
                            log::error!("原快捷键也装不回来：{restore}");
                        }
                    }
                }
                Err(format!("`{configured}` 已被别的程序占用（{error}）"))
            }
        }
    }

    /// 当前有没有生效的组合。
    pub fn is_active(&self) -> bool {
        self.registered.is_some()
    }

    /// 这个写法是不是当前生效的那个（按 id 比：`Ctrl+Alt+L` 与 `alt+ctrl+l` 算同一个）。
    ///
    /// 录制时用它跳过「探测可用性」：当前生效的组合正被我们自己占着，
    /// 拿它去 `RegisterHotKey` 必然失败。
    pub fn is_active_value(&self, value: &str) -> bool {
        match (self.registered, parse(value)) {
            (Some(registered), Ok(wanted)) => registered == wanted,
            _ => false,
        }
    }

    /// 是不是用了回退组合（配置的组合被占用）。
    pub fn fallback_used(&self) -> bool {
        self.fallback_used
    }

    /// 实际生效的写法。可能不等于配置值（走了回退），也可能为空（没有生效的）。
    pub fn actual(&self) -> &str {
        &self.actual
    }

    /// 注册一个组合；失败时保持「没有生效的组合」。
    fn try_register(&mut self, value: &str) -> Result<(), String> {
        let keys = parse_usable(value)?;
        self.release();
        self._manager
            .register(keys)
            .map_err(|error| error.to_string())?;
        self.registered = Some(keys);
        ACTIVE_ID.store(keys.id(), Ordering::Relaxed);
        self.actual = value.to_string();
        Ok(())
    }

    fn release(&mut self) {
        if let Some(keys) = self.registered.take() {
            let _ = self._manager.unregister(keys);
        }
        ACTIVE_ID.store(0, Ordering::Relaxed);
        self.actual.clear();
    }
}

/// 等一次「按下」。到点没事件、或收到的不是当前注册的那个组合，都返回 `false`。
///
/// 事件一进通道就意味着用户刚按下——`Pressed` 是窗口过程收到 `WM_HOTKEY` 时
/// **同步**投递的（见模块头第 2 条）。把这段等待放在一条空的跨线程通道上，
/// 等待期间不占 CPU，事件从到达到被处理之间是亚毫秒级。
pub fn wait_press() -> bool {
    let Ok(event) = GlobalHotKeyEvent::receiver().recv_timeout(EVENT_WAIT) else {
        return false;
    };
    // 松开事件不能当成触发：否则按一次键会叫出两次窗口。
    if event.state() != HotKeyState::Pressed {
        return false;
    }
    let wanted = ACTIVE_ID.load(Ordering::Relaxed);
    wanted != 0 && event.id() == wanted
}

/// 名字表：`"v"` → [`Code::KeyV`]，`"`"` → [`Code::Backquote`]。
///
/// 用表而不是长 `match`，是为了让测试能把整整一表逐个走一遍——
/// 名字写错、名字重复（后者会静默遮蔽前一条）都只能在运行时才发现。
const KEYS: &[(&str, Code)] = &[
    // 字母
    ("a", Code::KeyA),
    ("b", Code::KeyB),
    ("c", Code::KeyC),
    ("d", Code::KeyD),
    ("e", Code::KeyE),
    ("f", Code::KeyF),
    ("g", Code::KeyG),
    ("h", Code::KeyH),
    ("i", Code::KeyI),
    ("j", Code::KeyJ),
    ("k", Code::KeyK),
    ("l", Code::KeyL),
    ("m", Code::KeyM),
    ("n", Code::KeyN),
    ("o", Code::KeyO),
    ("p", Code::KeyP),
    ("q", Code::KeyQ),
    ("r", Code::KeyR),
    ("s", Code::KeyS),
    ("t", Code::KeyT),
    ("u", Code::KeyU),
    ("v", Code::KeyV),
    ("w", Code::KeyW),
    ("x", Code::KeyX),
    ("y", Code::KeyY),
    ("z", Code::KeyZ),
    // 数字
    ("0", Code::Digit0),
    ("1", Code::Digit1),
    ("2", Code::Digit2),
    ("3", Code::Digit3),
    ("4", Code::Digit4),
    ("5", Code::Digit5),
    ("6", Code::Digit6),
    ("7", Code::Digit7),
    ("8", Code::Digit8),
    ("9", Code::Digit9),
    // 功能键
    ("f1", Code::F1),
    ("f2", Code::F2),
    ("f3", Code::F3),
    ("f4", Code::F4),
    ("f5", Code::F5),
    ("f6", Code::F6),
    ("f7", Code::F7),
    ("f8", Code::F8),
    ("f9", Code::F9),
    ("f10", Code::F10),
    ("f11", Code::F11),
    ("f12", Code::F12),
    // 命名键
    ("space", Code::Space),
    ("tab", Code::Tab),
    ("enter", Code::Enter),
    ("return", Code::Enter),
    ("esc", Code::Escape),
    ("escape", Code::Escape),
    ("backspace", Code::Backspace),
    ("up", Code::ArrowUp),
    ("down", Code::ArrowDown),
    ("left", Code::ArrowLeft),
    ("right", Code::ArrowRight),
    ("insert", Code::Insert),
    ("delete", Code::Delete),
    ("home", Code::Home),
    ("end", Code::End),
    ("pageup", Code::PageUp),
    ("pagedown", Code::PageDown),
    // 符号（键盘上写什么名字就是什么）
    ("`", Code::Backquote),
    ("-", Code::Minus),
    ("=", Code::Equal),
    ("[", Code::BracketLeft),
    ("]", Code::BracketRight),
    (",", Code::Comma),
    (".", Code::Period),
    ("/", Code::Slash),
    (";", Code::Semicolon),
    ("'", Code::Quote),
    ("\\", Code::Backslash),
];

/// 解析 `"Win+V"` / `"Ctrl+`"` / `"Alt+Shift+V"`。
///
/// 修饰键别名与 Windows 上的习惯写法对齐：`win` / `super` / `meta` 都指 `Win`。
pub fn parse(value: &str) -> Result<HotKey, String> {
    let mut modifiers = Modifiers::empty();
    let mut key: Option<Code> = None;

    for part in value.split('+') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= Modifiers::CONTROL,
            "alt" => modifiers |= Modifiers::ALT,
            "shift" => modifiers |= Modifiers::SHIFT,
            "win" | "super" | "meta" => modifiers |= Modifiers::SUPER,
            name => key = key_code(name),
        }
    }

    let key = key.ok_or_else(|| format!("`{value}` 里没有按键"))?;
    Ok(HotKey::new(Some(modifiers), key))
}

/// 把一个 GPUI 按键转成配置里的写法（`Ctrl+Shift+X`）。
///
/// 录制用。**必须带修饰键**：没有修饰键的组合会被 [`parse_usable`] 拒绝，
/// 写进配置只会得到「注册失败」——而全局热键更严重，注册一个裸键等于把那个键
/// 从所有应用手里抢走。
///
/// 返回 `None` 的三种情况：只按下了修饰键（还没有主键）、没有修饰键、
/// 或者那个键不在 [`KEYS`] 表里。
pub fn from_keystroke(keystroke: &Keystroke) -> Option<String> {
    let modifiers = keystroke.modifiers;
    let mut parts: Vec<&str> = Vec::new();
    if modifiers.control {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.platform {
        parts.push("Win");
    }
    if parts.is_empty() {
        return None;
    }

    // GPUI 对符号键给的名字是 W3C 那一套（`minus` / `bracketleft`），而配置里
    // 用的是键帽上的字符——两张表要在这一处对齐。
    let raw = keystroke.key.to_ascii_lowercase();
    let name = match raw.as_str() {
        "minus" => "-",
        "equal" => "=",
        "bracketleft" => "[",
        "bracketright" => "]",
        "backslash" => "\\",
        "semicolon" => ";",
        "quote" => "'",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "backquote" | "grave" => "`",
        other => other,
    };

    let canonical = KEYS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(candidate, _)| *candidate)?;
    parts.push(canonical);
    Some(parts.join("+"))
}

/// 解析一个**能用**的全局快捷键：除了写法，还要求带修饰键。
///
/// 没有修饰键的组合（单个 `C`、单个 `F5`）在这里一律拒绝：全局热键会被系统
/// **在所有应用里**抢走那个键，注册一个裸 `C` 等于把键盘打瘫。
pub fn parse_usable(value: &str) -> Result<HotKey, String> {
    let key = parse(value)?;
    if key.mods.is_empty() {
        return Err(format!(
            "`{value}` 没有修饰键；全局快捷键必须带 Ctrl、Alt、Shift 或 Win"
        ));
    }
    Ok(key)
}

/// 试一下这个组合**此刻**能不能被系统接受（注册后立刻注销）。
///
/// 只回答「能不能用」，不留任何注册——真正的注册归 [`Hotkey`]。
///
/// 为什么要它：**被别的程序占用的组合，和写法错误的症状一模一样**——都是注册
/// 失败，而用户只看到「录了快捷键，按下去没反应」。录制时在按下的那一刻问一次，
/// 就能当场让他换一个。
///
/// 只能当**提示**用：从探测到真正注册之间还有一个窗口期，别的程序可能正好在
/// 这时候抢走。真正的判据始终是注册结果本身。
pub fn probe_registerable(value: &str) -> Result<(), String> {
    let keys = parse_usable(value)?;
    let manager = GlobalHotKeyManager::new().map_err(|error| error.to_string())?;
    manager.register(keys).map_err(|error| error.to_string())?;
    // 探测完立刻放手：留着它就不叫探测，而是真的把它占了。
    let _ = manager.unregister(keys);
    Ok(())
}

fn key_code(name: &str) -> Option<Code> {
    KEYS.iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, code)| *code)
}

// ---------------------------------------------------------------------------
// 接管资源管理器占着的 `Win+字母`（照 ClipX 接管 `Win+V` 的做法）
// ---------------------------------------------------------------------------

/// `DisabledHotkeys` 所在的键。它是一串**字母集合**：写进去的字母，资源管理器
/// 启动时不再为它注册外壳快捷键，于是 `Win+字母` 空出来给别的程序。
const ADVANCED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
const DISABLED_HOTKEYS: &str = "DisabledHotkeys";

/// 这个组合是不是「纯 `Win+字母`」；是就返回那个字母。
///
/// 只有这一族会被资源管理器占着（`Win+W` 开小组件、`Win+E` 开资源管理器……），
/// `RegisterHotKey` 一律返回「已被占用」。带别的修饰键的（`Win+Shift+W`、`Ctrl+Win+W`）
/// 是别的程序的组合，外壳不碰，也就不用写注册表。
pub fn win_letter(value: &str) -> Option<char> {
    // 写法认不出（或没有按键）就不是我们管的组合。
    let keys = parse(value).ok()?;
    if keys.mods != Modifiers::SUPER {
        return None;
    }
    let (name, _) = KEYS.iter().find(|(_, code)| *code == keys.key)?;
    let mut chars = name.chars();
    let letter = chars.next()?;
    // 只认单字母：`esc`、`f1` 这些不是字母，开头那个字符也不是字母。
    (chars.next().is_none() && letter.is_ascii_alphabetic()).then_some(letter)
}

/// 往 `DisabledHotkeys` 里加上这个字母，让资源管理器启动时不再注册它。
///
/// **写入本身不会立刻生效**：资源管理器只在启动时读这个值，所以要等它重启
/// （或重新登录）才轮得到我们注册。这一点调用方必须如实告诉用户。
///
/// 返回值说明**这个字母是不是我们加的**：`true` = 是我们加的，调用方必须记进
/// 配置，因为关掉功能时只能移除自己加的那一个；`false` = 值里本来就有（用户
/// 可能为别的原因早就设过），我们一个字都没改，将来也不该由我们删。
pub fn suppress_system_win_letter(letter: char) -> Result<bool, String> {
    let key = open_advanced()?;
    let current = read_disabled_hotkeys(&key)?;

    match with_letter_added(&current, letter) {
        None => {
            log::info!(
                "`{DISABLED_HOTKEYS}` 里本来就有 {}，不动它",
                letter.to_ascii_uppercase()
            );
            Ok(false)
        }
        Some(updated) => {
            key.set_value(DISABLED_HOTKEYS, &updated)
                .map_err(|error| format!("写 `{DISABLED_HOTKEYS}` 失败：{error}"))?;
            log::info!(
                "已把 {} 加进 `{DISABLED_HOTKEYS}`（原来是 `{current}`）：资源管理器重启后 Win+{} 归我们",
                letter.to_ascii_uppercase(),
                letter.to_ascii_uppercase()
            );
            Ok(true)
        }
    }
}

/// 把**我们加过**的那个字母拿掉。只在配置记着「这个字母是我们加的」时调用。
pub fn release_system_win_letter(letter: char) -> Result<(), String> {
    let key = open_advanced()?;
    let current = read_disabled_hotkeys(&key)?;

    let Some(updated) = with_letter_removed(&current, letter) else {
        // 已经被别人改掉了（或被清空）。没有要撤的东西就是成功。
        log::info!("`{DISABLED_HOTKEYS}` 里已经没有这个字母，无需改动");
        return Ok(());
    };

    if updated.is_empty() {
        // 空串与「整个值不存在」在系统看来都是「没有禁用任何外壳快捷键」。删掉这个
        // 值比留一个空串干净：留空串会让我们看起来动过用户的东西。
        key.delete_value(DISABLED_HOTKEYS)
            .map_err(|error| format!("删 `{DISABLED_HOTKEYS}` 失败：{error}"))?;
    } else {
        key.set_value(DISABLED_HOTKEYS, &updated)
            .map_err(|error| format!("写 `{DISABLED_HOTKEYS}` 失败：{error}"))?;
    }
    log::info!("已从 `{DISABLED_HOTKEYS}` 摘掉我们的字母（原来是 `{current}`）");
    Ok(())
}

fn open_advanced() -> Result<winreg::RegKey, String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

    winreg::RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(ADVANCED_KEY, KEY_READ | KEY_WRITE)
        .map_err(|error| format!("打不开注册表 `{ADVANCED_KEY}`：{error}"))
}

/// 值不存在等同于空串。
///
/// **读不出来就不能写**：拿不到原值就不知道集合里还有什么，写进去等于覆盖用户的
/// 设置。所以除了「值不存在」之外一律报错。
fn read_disabled_hotkeys(key: &winreg::RegKey) -> Result<String, String> {
    match key.get_value::<String, _>(DISABLED_HOTKEYS) {
        Ok(value) => Ok(value),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("读 `{DISABLED_HOTKEYS}` 失败：{error}")),
    }
}

/// 把字母加进集合。已经在里面（不分大小写）就返回 `None` = 无需改动。
///
/// **追加而不是重写**：用户可能已经有 `X`、`Z` 之类。这里只往末尾接一个字符，
/// 其余原样保留——包括大小写与我们不认识的字符。
fn with_letter_added(current: &str, letter: char) -> Option<String> {
    if contains_letter(current, letter) {
        return None;
    }
    Some(format!("{current}{}", letter.to_ascii_uppercase()))
}

/// 把字母从集合里拿掉。本来就不在里面就返回 `None`。
fn with_letter_removed(current: &str, letter: char) -> Option<String> {
    if !contains_letter(current, letter) {
        return None;
    }
    Some(
        current
            .chars()
            .filter(|candidate| !candidate.eq_ignore_ascii_case(&letter))
            .collect(),
    )
}

/// 集合里有没有这个字母。**不分大小写**：系统惯例是大写，但用户手写小写也该被
/// 认出来，否则我们会往 `"w"` 后面再接一个 `W`，变成两个。
fn contains_letter(set: &str, letter: char) -> bool {
    set.chars()
        .any(|candidate| candidate.eq_ignore_ascii_case(&letter))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_win_letter_belongs_to_the_shell() {
        // 这一族才需要写 `DisabledHotkeys` 让外壳让出来。
        assert_eq!(win_letter("Win+W"), Some('w'));
        assert_eq!(win_letter("win+e"), Some('e'));
        assert_eq!(win_letter("Super+V"), Some('v'));
        assert_eq!(win_letter(" Win + W "), Some('w'));

        // 带别的修饰键的是别的程序的组合，外壳不碰：写注册表只会白白禁掉它。
        assert_eq!(win_letter("Win+Shift+W"), None);
        assert_eq!(win_letter("Ctrl+Alt+W"), None);
        assert_eq!(win_letter("Alt+Win+W"), None);

        // 不是字母的键即便只有 Win 也不算。
        assert_eq!(win_letter("Win+F1"), None);
        assert_eq!(win_letter("Win+Space"), None);
        assert_eq!(win_letter("W"), None);
        assert_eq!(win_letter(""), None);
    }

    #[test]
    fn the_default_goes_through_the_shell_takeover() {
        // 钉住一件事：默认值必须是纯 `Win+字母`，否则接管那条路永远是死代码，
        // 「默认是 Win+W」这句话也就不成立了。
        assert_eq!(
            win_letter(crate::core::settings::DEFAULT_OPEN_WINDOW_HOTKEY),
            Some('w')
        );
    }

    #[test]
    fn adding_a_letter_appends_instead_of_rewriting() {
        // `DisabledHotkeys` 是一个**字母集合**，用户可能早就有别的字母。
        // 整串重写会一并清掉它们——「改一个开关，丢一堆设置」。
        assert_eq!(with_letter_added("", 'W').as_deref(), Some("W"));
        assert_eq!(with_letter_added("XZ", 'W').as_deref(), Some("XZW"));
        // 大小写原样保留：那是用户自己设的写法。
        assert_eq!(with_letter_added("xz", 'W').as_deref(), Some("xzW"));
    }

    #[test]
    fn a_letter_already_present_is_never_added_twice() {
        // 返回 `None` 的含义是「无需改动」，调用方据此不写注册表、也不记在自己名下。
        assert_eq!(with_letter_added("W", 'W'), None);
        assert_eq!(with_letter_added("w", 'W'), None);
        assert_eq!(with_letter_added("XwZ", 'W'), None);
    }

    #[test]
    fn removing_takes_out_only_our_letter() {
        // 只摘自己加的，别的字符原样留在原处。
        assert_eq!(with_letter_removed("XZW", 'W').as_deref(), Some("XZ"));
        assert_eq!(with_letter_removed("WX", 'W').as_deref(), Some("X"));
        assert_eq!(with_letter_removed("xw", 'W').as_deref(), Some("x"));
    }

    #[test]
    fn removing_a_letter_that_is_not_there_changes_nothing() {
        // 没有可摘的就不该动注册表——留空串会让我们看起来动过用户的东西。
        assert_eq!(with_letter_removed("", 'W'), None);
        assert_eq!(with_letter_removed("XZ", 'W'), None);
    }

    #[test]
    fn every_table_name_is_unique_and_reachable() {        // 重复的名字会静默遮蔽前一条：`("esc", Escape)` 与 `("esc", F1)` 并存时
        // 只有先写的生效，而看代码很难发现。
        let mut names: Vec<&str> = KEYS.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before, "键名表里有重复项");

        for (name, code) in KEYS {
            assert_eq!(key_code(name), Some(*code), "{name} 查不到");
        }
    }

    #[test]
    fn modifier_aliases_all_mean_the_windows_key() {
        let expected = HotKey::new(Some(Modifiers::SUPER), Code::KeyV).id();
        for value in ["Win+V", "win+v", "Super+V", "Meta+V", " Win + V "] {
            assert_eq!(parse(value).unwrap().id(), expected, "{value}");
        }
    }

    #[test]
    fn modifier_order_does_not_matter() {
        assert_eq!(
            parse("Ctrl+Alt+V").unwrap().id(),
            parse("Alt+Ctrl+V").unwrap().id()
        );
    }

    #[test]
    fn several_modifiers_combine() {
        let expected = HotKey::new(
            Some(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT),
            Code::KeyV,
        );
        assert_eq!(parse("Ctrl+Alt+Shift+V").unwrap().id(), expected.id());
    }

    #[test]
    fn a_hotkey_without_a_key_is_rejected() {
        // 只写修饰键是最容易犯的配置错误：这样的热键永远不可能触发。
        assert!(parse("Ctrl+Alt").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn a_hotkey_without_a_modifier_is_refused() {
        // 裸键会被系统在所有应用里抢走，一个 `C` 就够让别的程序没法打字。
        assert!(parse_usable("C").is_err());
        assert!(parse_usable("F5").is_err());
        assert!(parse_usable("Ctrl+C").is_ok());
    }

    #[test]
    fn an_unknown_key_name_is_rejected_rather_than_ignored() {
        // 静默忽略会得到一个「没有按键的热键」，比报错更难查。
        let error = parse("Win+NoSuchKey").unwrap_err();
        assert!(error.contains("NoSuchKey"), "{error}");
    }

    #[test]
    fn the_default_and_every_fallback_parse() {
        // 默认值与前排回退链里任何一个写错，都只会在运行时才暴露。
        let configured = crate::core::settings::DEFAULT_OPEN_WINDOW_HOTKEY;
        assert!(
            parse_usable(configured).is_ok(),
            "默认快捷键 `{configured}` 解析失败"
        );
        for candidate in FALLBACKS {
            assert!(
                parse_usable(candidate).is_ok(),
                "回退快捷键 `{candidate}` 解析失败"
            );
        }
    }

    #[test]
    fn the_fallback_chain_does_not_start_with_the_default() {
        // 回退链的第一条若与默认相同，等于没有回退。
        let configured = crate::core::settings::DEFAULT_OPEN_WINDOW_HOTKEY;
        assert_ne!(
            parse(FALLBACKS[0]).unwrap().id(),
            parse(configured).unwrap().id()
        );

        // 重复项只会让同一次尝试白跑一遍。
        let mut ids: Vec<u32> = FALLBACKS
            .iter()
            .map(|value| parse(value).unwrap().id())
            .collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before, "回退链里有重复组合");
    }
}
