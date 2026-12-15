//! Modern Audio Center rendering and hit-testing for `nfua-sound-rs`
//! (Main Audio Center window, `<device> Properties` sub-dialog, and `F1` Help modal).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::mix_rgb;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_ui::math_ui::{self, SQUIRCLE_N};

use crate::icons::SoundIconCache;
use crate::pa::{self, Direction, Snapshot};
use crate::sounds::{self, SchemeModel, SoundSettings};
use crate::theme::{Palette, Rgb};

pub const MAIN_DEFAULT_W: i32 = 760;
pub const MAIN_DEFAULT_H: i32 = 560;
pub const MAIN_MIN_W: i32 = 620;
pub const MAIN_MIN_H: i32 = 440;

pub const PROPS_DEFAULT_W: i32 = 500;
pub const PROPS_DEFAULT_H: i32 = 500;
pub const PROPS_MIN_W: i32 = 420;
pub const PROPS_MIN_H: i32 = 420;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainTab {
    Playback,
    Recording,
    Mixer,
    Profiles,
    Sounds,
    Communications,
}

impl MainTab {
    pub const PRIMARY: [MainTab; 5] = [
        MainTab::Playback,
        MainTab::Recording,
        MainTab::Mixer,
        MainTab::Profiles,
        MainTab::Sounds,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::Recording => "recording",
            Self::Mixer => "mixer",
            Self::Profiles => "profiles",
            Self::Sounds => "sounds",
            Self::Communications => "communications",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "playback" | "output" => Some(Self::Playback),
            "recording" | "input" => Some(Self::Recording),
            "mixer" | "apps" | "apps-mixer" => Some(Self::Mixer),
            "profiles" | "cards" | "profiles-cards" => Some(Self::Profiles),
            "sounds" => Some(Self::Sounds),
            "communications" => Some(Self::Communications),
            _ => None,
        }
    }

    pub fn direction(self) -> Option<Direction> {
        match self {
            Self::Playback => Some(Direction::Playback),
            Self::Recording => Some(Direction::Recording),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainHit {
    Tab(MainTab),
    TabBarBg,
    ToggleShowDisabled,
    ToggleShowDisconnected,
    ToggleBtStereoLock,
    DeviceCard(Direction, usize),
    DeviceListBg(Direction),
    DeviceScroll(Direction),
    DeviceSlider(Direction, usize),
    DeviceMute(Direction, usize),
    CardSetDefault(Direction, usize),
    CardProperties(Direction, usize),
    CardTest(usize),
    CardListenToggle(usize),
    CardToggleEnable(Direction, usize),
    MixerScroll,
    StreamSlider(i64),
    StreamMute(i64),
    StreamOutputCombo(i64),
    /// Remembered route (index into `Snapshot::idle_routes`) of an app that plays nothing now.
    IdleRouteCombo(usize),
    IdleRouteForget(usize),
    ProfilesScroll,
    CardProfilePill(usize, usize),
    CardDevMgr(usize),
    EnableEventSounds,
    SchemeCombo,
    EventRow(usize),
    EventScroll,
    TestEvent,
    NoneEvent,
    BrowseEvent,
    OpenCommunications,
    BackToSounds,
    CommRadio(usize),
    RefreshBtn,
    CloseBtn,
    FooterSetDefault,
    FooterProperties,
    FooterConfigure,
    AboutOk,
}

impl MainHit {
    /// Returns `(direction, row_index)` when hovering any part of a device card so
    /// moving the cursor onto inner sliders/buttons keeps the card highlighted cleanly.
    pub fn device_card(self) -> Option<(Direction, usize)> {
        match self {
            Self::DeviceCard(d, i)
            | Self::DeviceSlider(d, i)
            | Self::DeviceMute(d, i)
            | Self::CardSetDefault(d, i)
            | Self::CardProperties(d, i)
            | Self::CardToggleEnable(d, i) => Some((d, i)),
            Self::CardTest(i) => Some((Direction::Playback, i)),
            Self::CardListenToggle(i) => Some((Direction::Recording, i)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MainViewState {
    pub tab: MainTab,
    pub selected_playback: Option<String>,
    pub selected_recording: Option<String>,
    pub scroll_playback: i32,
    pub scroll_recording: i32,
    pub scroll_mixer: i32,
    pub scroll_profiles: i32,
    pub scroll_events: i32,
    pub selected_event: Option<usize>,
    pub dragging_device_vol: Option<(String, i32)>,
    pub dragging_stream_vol: Option<(i64, i32)>,
    pub hover_hit: Option<MainHit>,
    pub pressed_hit: Option<MainHit>,
    pub message: String,
    pub show_about: bool,
    pub error: Option<String>,
    pub levels: HashMap<String, f32>,
    pub bt_stereo_lock: bool,
}

impl Default for MainViewState {
    fn default() -> Self {
        Self {
            tab: MainTab::Playback,
            selected_playback: None,
            selected_recording: None,
            scroll_playback: 0,
            scroll_recording: 0,
            scroll_mixer: 0,
            scroll_profiles: 0,
            scroll_events: 0,
            selected_event: None,
            dragging_device_vol: None,
            dragging_stream_vol: None,
            hover_hit: None,
            pressed_hit: None,
            message: String::new(),
            show_about: false,
            error: None,
            levels: HashMap::new(),
            bt_stereo_lock: false,
        }
    }
}

impl MainViewState {
    pub fn selected_key(&self, dir: Direction) -> Option<&str> {
        match dir {
            Direction::Playback => self.selected_playback.as_deref(),
            Direction::Recording => self.selected_recording.as_deref(),
        }
    }

    pub fn set_selected_key(&mut self, dir: Direction, key: Option<String>) {
        match dir {
            Direction::Playback => self.selected_playback = key,
            Direction::Recording => self.selected_recording = key,
        }
    }

    pub fn scroll_mut(&mut self, dir: Direction) -> &mut i32 {
        match dir {
            Direction::Playback => &mut self.scroll_playback,
            Direction::Recording => &mut self.scroll_recording,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MainLayout {
    pub hits: Vec<(HitRect, MainHit)>,
    pub device_list_rect: Option<HitRect>,
    pub device_scroll_max: i32,
    pub device_scroll_thumb: Option<VScrollbar>,
    pub device_slider_rects: Vec<(String, HitRect)>,
    pub mixer_list_rect: Option<HitRect>,
    pub mixer_scroll_max: i32,
    pub mixer_scroll_thumb: Option<VScrollbar>,
    pub stream_slider_rects: Vec<(i64, HitRect)>,
    pub stream_combo_rects: Vec<(i64, HitRect)>,
    pub idle_combo_rects: Vec<(usize, HitRect)>,
    pub profiles_list_rect: Option<HitRect>,
    pub profiles_scroll_max: i32,
    pub profiles_scroll_thumb: Option<VScrollbar>,
    pub events_list_rect: Option<HitRect>,
    pub events_scroll_max: i32,
    pub events_scroll_thumb: Option<VScrollbar>,
    pub scheme_combo_rect: Option<HitRect>,
    pub footer_configure_rect: Option<HitRect>,
}

impl MainLayout {
    pub fn hit_test(&self, px: i32, py: i32) -> Option<MainHit> {
        for (r, h) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(*h);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Properties Dialog State & Hits
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropsTab {
    General,
    Levels,
    Advanced,
    Listen,
}

impl PropsTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Levels => "Levels",
            Self::Advanced => "Advanced",
            Self::Listen => "Listen",
        }
    }
}

pub(crate) fn is_uk() -> bool {
    i18n::active_locale() == "uk"
}

pub(crate) fn uk_plural(n: usize, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let abs = n % 100;
    let ones = abs % 10;
    if (11..=19).contains(&abs) {
        many
    } else if ones == 1 {
        one
    } else if (2..=4).contains(&ones) {
        few
    } else {
        many
    }
}

pub(crate) fn tr_sound<'a>(s: &'a str) -> Cow<'a, str> {
    let cat = i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    if !is_uk() {
        return Cow::Borrowed(s);
    }
    // The microphone filter's own capture device.
    if let Some(m) = [crate::micfx::Mode::Gate, crate::micfx::Mode::Suppression]
        .into_iter()
        .find(|m| m.device_description() == s)
    {
        return Cow::Borrowed(m.device_label("uk"));
    }
    match s {
        "Sound" => Cow::Borrowed("Звук"),
        "Sound — Audio Center" => Cow::Borrowed("Звук — Аудіоцентр"),
        "Audio Center" => Cow::Borrowed("Аудіоцентр"),
        "Audio Center — NFUA OS" => Cow::Borrowed("Аудіоцентр — NFUA OS"),
        "Native PipeWire / PulseAudio Audio Center" => {
            Cow::Borrowed("Нативний аудіоцентр PipeWire / PulseAudio")
        }
        "Playback" => Cow::Borrowed("Відтворення"),
        "Recording" => Cow::Borrowed("Запис"),
        "Mixer" => Cow::Borrowed("Мікшер"),
        "Profiles" => Cow::Borrowed("Профілі"),
        "Sounds" => Cow::Borrowed("Звуки"),
        "General" => Cow::Borrowed("Загальні"),
        "Levels" => Cow::Borrowed("Рівні"),
        "Advanced" => Cow::Borrowed("Додатково"),
        "Listen" => Cow::Borrowed("Прослуховування"),
        "Show Disabled" => Cow::Borrowed("Показати вимкнені"),
        "Show Disconnected" => Cow::Borrowed("Показати від’єднані"),
        "Show Disabled Devices" => Cow::Borrowed("Показати вимкнені пристрої"),
        "Show Disconnected Devices" => Cow::Borrowed("Показати від’єднані пристрої"),
        "No audio devices match the current filters." => {
            Cow::Borrowed("Немає аудіопристроїв, що відповідають поточним фільтрам.")
        }
        "Reading audio devices..." => Cow::Borrowed("Зчитування аудіопристроїв..."),
        "\u{2713} Default" => Cow::Borrowed("\u{2713} Типовий"),
        "Set Default" => Cow::Borrowed("Зробити типовим"),
        "Set as Default Device" => Cow::Borrowed("Зробити типовим пристроєм"),
        "Unplugged" => Cow::Borrowed("Від’єднано"),
        "Not plugged in" => Cow::Borrowed("Не підключено"),
        "Default" => Cow::Borrowed("Типовий"),
        "Disabled" => Cow::Borrowed("Вимкнено"),
        "Properties" => Cow::Borrowed("Властивості"),
        "Test" => Cow::Borrowed("Перевірити"),
        "Listen: On" => Cow::Borrowed("Прослух.: Увімк."),
        "Enable" => Cow::Borrowed("Увімкнути"),
        "Disable" => Cow::Borrowed("Вимкнути"),
        "Muted" => Cow::Borrowed("Без звуку"),
        "Lock Bluetooth headphones to High-Quality Stereo (don't drop to mono headset mic)" => {
            Cow::Borrowed("Фіксувати Bluetooth-навушники у високій якості стерео (не перемикати на моно-гарнітуру)")
        }
        "Per-app volume and mute; output choices are remembered" => {
            Cow::Borrowed("Гучність і звук для кожної програми; вибір виводу запам’ятовується")
        }
        "No applications are currently playing audio" => {
            Cow::Borrowed("Жодна програма зараз не відтворює звук")
        }
        "Start playback in a browser, media player, or game to adjust its per-app level or route it to any output device." => {
            Cow::Borrowed("Запустіть відтворення у браузері, плеєрі або грі, щоб керувати гучністю чи спрямувати звук на будь-який пристрій виводу.")
        }
        "Output Device (remembered)" => Cow::Borrowed("Пристрій виводу (запам’ятовано)"),
        "Output Device" => Cow::Borrowed("Пристрій виводу"),
        "Default Output" => Cow::Borrowed("Типовий вивід"),
        "Default output (do not remember)" => Cow::Borrowed("Типовий вивід (не запам’ятовувати)"),
        "Paused" => Cow::Borrowed("Пауза"),
        "Not connected" => Cow::Borrowed("Не підключено"),
        "Forget" => Cow::Borrowed("Забути"),
        "Not playing; used when it plays again" => {
            Cow::Borrowed("Не відтворює; застосується при наступному запуску")
        }
        "Plays on the default output until this device is back" => {
            Cow::Borrowed("Грає на типовому виводі, доки пристрій не повернеться")
        }
        "Click any profile pill to switch immediately" => {
            Cow::Borrowed("Натисніть профіль, щоб перемкнутися миттєво")
        }
        "No physical audio cards detected." => {
            Cow::Borrowed("Фізичні звукові карти не виявлено.")
        }
        "Device Manager" => Cow::Borrowed("Диспетчер пристроїв"),
        "Enable desktop event sounds" => Cow::Borrowed("Увімкнути звуки подій робочого столу"),
        "Sound Scheme:" => Cow::Borrowed("Звукова схема:"),
        "NFUA Default" => Cow::Borrowed("Типова NFUA"),
        "No Sounds" => Cow::Borrowed("Без звуків"),
        "Custom" => Cow::Borrowed("Користувацька"),
        "Event sounds are turned off." => Cow::Borrowed("Звуки подій вимкнено."),
        "All desktop event sounds are muted (No Sounds)." => {
            Cow::Borrowed("Усі звуки подій робочого столу вимкнено («Без звуків»).")
        }
        "Custom event sound overrides active." => {
            Cow::Borrowed("Діють користувацькі заміни звуків подій.")
        }
        "Select any program event below to preview or customize its sound." => {
            Cow::Borrowed("Виберіть подію нижче, щоб прослухати або змінити її звук.")
        }
        "Call Ducking..." => Cow::Borrowed("Приглушення дзвінків..."),
        "Program Events" => Cow::Borrowed("Програмні події"),
        "Select an event above" => Cow::Borrowed("Виберіть подію вище"),
        "(None)" => Cow::Borrowed("(Немає)"),
        "Browse..." => Cow::Borrowed("Огляд..."),
        "\u{2190} Back to Sounds" => Cow::Borrowed("\u{2190} Назад до звуків"),
        "Communications & Call Ducking: control how other audio behaves while you make or take voice calls." => {
            Cow::Borrowed("Зв’язок і приглушення дзвінків: керуйте поведінкою інших звуків під час голосових викликів.")
        }
        "Mute all other sounds" => Cow::Borrowed("Вимкнути всі інші звуки"),
        "Reduce the volume of other sounds by 80%" => {
            Cow::Borrowed("Зменшити гучність інших звуків на 80%")
        }
        "Reduce the volume of other sounds by 50%" => {
            Cow::Borrowed("Зменшити гучність інших звуків на 50%")
        }
        "Do nothing" => Cow::Borrowed("Нічого не робити"),
        "Only \u{201c}Do nothing\u{201d} is active on this sound server: PipeWire has no automatic role-ducking module enabled and exposes one default device per direction." => {
            Cow::Borrowed("На цьому звуковому сервері активний лише варіант «Нічого не робити»: PipeWire не має увімкненого модуля автоприглушення за ролями та надає один типовий пристрій на напрямок.")
        }
        "Refresh" => Cow::Borrowed("Оновити"),
        "Close" => Cow::Borrowed("Закрити"),
        "Configure" => Cow::Borrowed("Налаштувати"),
        "Audio Server" => Cow::Borrowed("Звуковий сервер"),
        "Connecting..." => Cow::Borrowed("З’єднання..."),
        "1 \u{2013} 5 / Ctrl+Tab" => Cow::Borrowed("1 \u{2013} 5 / Ctrl+Tab"),
        "Switch Audio Center tabs" => Cow::Borrowed("Перемикання вкладок Аудіоцентру"),
        "Up / Down" => Cow::Borrowed("Вгору / Вниз"),
        "Select device or sound event" => Cow::Borrowed("Вибір пристрою або звукової події"),
        "Enter / Double-Click" => Cow::Borrowed("Enter / Подвійний клік"),
        "Open Device Properties" => Cow::Borrowed("Відкрити властивості пристрою"),
        "Right-Click" => Cow::Borrowed("Права кнопка"),
        "Test, Disable/Enable, Default, Theme" => {
            Cow::Borrowed("Перевірка, Увімк./Вимк., Типовий, Тема")
        }
        "Refresh devices & streams" => Cow::Borrowed("Оновити пристрої та потоки"),
        "F1 / Esc" => Cow::Borrowed("F1 / Esc"),
        "Toggle Help / Close window" => Cow::Borrowed("Довідка / Закрити вікно"),
        "OK" => Cow::Borrowed("Гаразд"),
        "Cancel" => Cow::Borrowed("Скасувати"),
        "Apply" => Cow::Borrowed("Застосувати"),
        "Controller Information" => Cow::Borrowed("Відомості про контролер"),
        "Jack Information" => Cow::Borrowed("Відомості про роз’єми"),
        "No jack information" => Cow::Borrowed("Немає відомостей про роз’єми"),
        "Connector:" => Cow::Borrowed("Роз’єм:"),
        "Profile:" => Cow::Borrowed("Профіль:"),
        "Device usage:" => Cow::Borrowed("Застосування:"),
        "Use this device (enable)" => Cow::Borrowed("Використовувати цей пристрій (увімк.)"),
        "Don't use this device (disable)" => Cow::Borrowed("Не використовувати цей пристрій (вимк.)"),
        "not available" => Cow::Borrowed("недоступно"),
        "Balance..." => Cow::Borrowed("Баланс..."),
        "Channel Balance" => Cow::Borrowed("Баланс каналів"),
        "Default Format" => Cow::Borrowed("Типовий формат"),
        "The sample rate and bit depth used by the sound server:" => {
            Cow::Borrowed("Частота дискретизації та бітність звукового сервера:")
        }
        "PipeWire runs every device at the graph's active rate and chooses the format dynamically." => {
            Cow::Borrowed("PipeWire запускає кожен пристрій на активній частоті графа і динамічно підбирає формат.")
        }
        "Listen to this device" => Cow::Borrowed("Прослуховувати цей пристрій"),
        "Listen to This Device" => Cow::Borrowed("Прослуховувати цей пристрій"),
        "Stop Listening" => Cow::Borrowed("Зупинити прослуховування"),
        "Test Speaker / Output" => Cow::Borrowed("Перевірити динамік / вивід"),
        "Connector / Port" => Cow::Borrowed("Роз’єм / Порт"),
        "Card Profile" => Cow::Borrowed("Профіль карти"),
        "Open in Device Manager..." => Cow::Borrowed("Відкрити в Диспетчері пристроїв..."),
        "Open Profiles Tab..." => Cow::Borrowed("Відкрити вкладку «Профілі»..."),
        "Theme" => Cow::Borrowed("Тема"),
        "Follow the shell" => Cow::Borrowed("Як в оболонці"),
        "Dark" => Cow::Borrowed("Темна"),
        "Light" => Cow::Borrowed("Світла"),
        "About Sound..." => Cow::Borrowed("Про програму «Звук»..."),
        "Playback through this device:" => Cow::Borrowed("Відтворювати через цей пристрій:"),
        "Default Playback Device" => Cow::Borrowed("Типовий пристрій відтворення"),
        "Routes this input through a playback device via a tagged loopback module that this dialog manages cleanly (foreign modules are never touched)." => {
            Cow::Borrowed("Спрямовує цей вхід на пристрій відтворення через тегований модуль зворотної петлі, яким керує лише цей діалог (сторонні модулі не зачіпаються).")
        }
        "This device is gone (unplugged or switched off elsewhere): nothing here can be changed until it is back." => {
            Cow::Borrowed("Цей пристрій зник (від’єднано або вимкнено ззовні): нічого не можна змінити, доки він не повернеться.")
        }
        "Read-only in automation session: WirePlumber config not modified." => {
            Cow::Borrowed("Лише читання у сесії автоматизації: конфігурацію WirePlumber не змінено.")
        }
        "Bluetooth High-Quality Stereo (A2DP) lock enabled." => {
            Cow::Borrowed("Фіксацію Bluetooth у високій якості стерео (A2DP) увімкнено.")
        }
        "Bluetooth High-Quality Stereo (A2DP) lock disabled." => {
            Cow::Borrowed("Фіксацію Bluetooth у високій якості стерео (A2DP) вимкнено.")
        }
        "unknown" => Cow::Borrowed("невідомо"),
        "Mono" => Cow::Borrowed("Моно"),
        "Sub" => Cow::Borrowed("Саб"),
        "Rear L" => Cow::Borrowed("Задн. Л"),
        "Rear R" => Cow::Borrowed("Задн. П"),
        "Side L" => Cow::Borrowed("Бічн. Л"),
        "Side R" => Cow::Borrowed("Бічн. П"),
        "Rear C" => Cow::Borrowed("Задн. Ц"),
        "L" => Cow::Borrowed("Л"),
        "R" => Cow::Borrowed("П"),
        "C" => Cow::Borrowed("Ц"),
        "plugged in" => Cow::Borrowed("підключено"),
        "unplugged" => Cow::Borrowed("від’єднано"),
        "no jack detection" => Cow::Borrowed("без визначення роз’єму"),
        "Speakers" => Cow::Borrowed("Динаміки"),
        "Microphone" => Cow::Borrowed("Мікрофон"),
        "Choose Sound File" => Cow::Borrowed("Виберіть звуковий файл"),
        "Sound Files" => Cow::Borrowed("Звукові файли"),
        "Default Beep" => Cow::Borrowed("Типовий сигнал"),
        "Error" => Cow::Borrowed("Помилка"),
        "Exclamation" => Cow::Borrowed("Попередження"),
        "Asterisk" => Cow::Borrowed("Зірочка"),
        "Device Connect" => Cow::Borrowed("Підключення пристрою"),
        "Device Disconnect" => Cow::Borrowed("Відключення пристрою"),
        "New Text Message Notification" => Cow::Borrowed("Нове текстове повідомлення"),
        "Notification" => Cow::Borrowed("Сповіщення"),
        "Complete" => Cow::Borrowed("Завершено"),
        "Empty Trash" => Cow::Borrowed("Очищення кошика"),
        "Window Attention" => Cow::Borrowed("Увага до вікна"),
        "Power Plugged In" => Cow::Borrowed("Живлення підключено"),
        "Power Unplugged" => Cow::Borrowed("Живлення відключено"),
        "Sign In" => Cow::Borrowed("Вхід до системи"),
        "Sign Out" => Cow::Borrowed("Вихід із системи"),
        "Screen Capture" => Cow::Borrowed("Знімок екрана"),
        "Camera Shutter" => Cow::Borrowed("Затвор камери"),
        "Alarm" => Cow::Borrowed("Будильник"),
        "Incoming Call" => Cow::Borrowed("Вхідний виклик"),
        "Suspend Error" => Cow::Borrowed("Помилка сну"),
        "Volume Change" => Cow::Borrowed("Зміна гучності"),
        "Network Connected" => Cow::Borrowed("Мережу підключено"),
        "Network Disconnected" => Cow::Borrowed("Мережу відключено"),
        "Test Signal" => Cow::Borrowed("Тестовий сигнал"),
        "running" => Cow::Borrowed("активний"),
        "idle" => Cow::Borrowed("очікування"),
        "suspended" => Cow::Borrowed("призупинено"),
        _ => Cow::Borrowed(s),
    }
}

#[inline]
pub(crate) fn tr_tpl(en: &'static str, uk_fallback: &'static str) -> &'static str {
    let translated = i18n::tr(en);
    if translated == en && i18n::current_locale() == "uk" {
        uk_fallback
    } else {
        translated
    }
}

pub(crate) fn tr_props_title(dev_title: &str) -> String {
    let dt = tr_sound(dev_title);
    tr_tpl("{0} Properties", "Властивості: {0}").replace("{0}", &dt)
}

/// Ukrainian for the reasons the sound helpers give (the server's own text in brackets stays).
pub(crate) fn tr_err_detail(err: &str) -> Cow<'_, str> {
    if !is_uk() {
        return Cow::Borrowed(err);
    }
    const EXACT: &[(&str, &str)] = &[
        ("pactl is not installed", "pactl не встановлено"),
        ("no such stream", "такого потоку немає"),
        ("a disabled device cannot be the default", "вимкнений пристрій не може бути типовим"),
        ("only a recording device can be listened to", "прослуховувати можна лише пристрій запису"),
        (
            "Read-only in automation session: WirePlumber config not modified.",
            "Автоматизований сеанс лише для читання: конфігурацію WirePlumber не змінено.",
        ),
    ];
    const WRAPPED: &[(&str, &str)] = &[
        ("the sound server does not answer (", "звуковий сервер не відповідає ("),
        ("the sound server refused it (", "звуковий сервер відхилив запит ("),
    ];
    if let Some((_, uk)) = EXACT.iter().find(|(en, _)| *en == err) {
        return Cow::Borrowed(uk);
    }
    for (en, uk) in WRAPPED {
        if let Some(rest) = err.strip_prefix(en) {
            return Cow::Owned(format!("{uk}{rest}"));
        }
    }
    Cow::Borrowed(err)
}

pub(crate) fn tr_action_err(what: &str, err: &str) -> String {
    let err = tr_err_detail(err);
    let err = err.as_ref();
    match what {
        "change connector" => tr_tpl(
            "Could not change connector: {0}",
            "Не вдалося змінити роз\u{2019}єм: {0}",
        )
        .replace("{0}", err),
        "switch profile" => tr_tpl(
            "Could not switch profile: {0}",
            "Не вдалося перемкнути профіль: {0}",
        )
        .replace("{0}", err),
        "set the default device" => tr_tpl(
            "Could not set the default device: {0}",
            "Не вдалося встановити типовий пристрій: {0}",
        )
        .replace("{0}", err),
        "change volume" => tr_tpl(
            "Could not change volume: {0}",
            "Не вдалося змінити гучність: {0}",
        )
        .replace("{0}", err),
        "toggle mute" => tr_tpl(
            "Could not toggle mute: {0}",
            "Не вдалося перемкнути звук: {0}",
        )
        .replace("{0}", err),
        "stop listening" => tr_tpl(
            "Could not stop listening: {0}",
            "Не вдалося зупинити прослуховування: {0}",
        )
        .replace("{0}", err),
        "listen to device" => tr_tpl(
            "Could not listen to device: {0}",
            "Не вдалося увімкнути прослуховування пристрою: {0}",
        )
        .replace("{0}", err),
        "change app volume" => tr_tpl(
            "Could not change app volume: {0}",
            "Не вдалося змінити гучність програми: {0}",
        )
        .replace("{0}", err),
        "toggle app mute" => tr_tpl(
            "Could not toggle app mute: {0}",
            "Не вдалося перемкнути звук програми: {0}",
        )
        .replace("{0}", err),
        "change the output of the app" => tr_tpl(
            "Could not change the output of the app: {0}",
            "Не вдалося змінити вивід програми: {0}",
        )
        .replace("{0}", err),
        "change card profile" => tr_tpl(
            "Could not change card profile: {0}",
            "Не вдалося змінити профіль карти: {0}",
        )
        .replace("{0}", err),
        "enable the device" => tr_tpl(
            "Could not enable the device: {0}",
            "Не вдалося увімкнути пристрій: {0}",
        )
        .replace("{0}", err),
        "disable the device" => tr_tpl(
            "Could not disable the device: {0}",
            "Не вдалося вимкнути пристрій: {0}",
        )
        .replace("{0}", err),
        "change it" => tr_tpl(
            "Could not change it: {0}",
            "Не вдалося змінити параметр: {0}",
        )
        .replace("{0}", err),
        other => tr_tpl("Could not {0}: {1}", "Не вдалося {0}: {1}")
            .replace("{0}", other)
            .replace("{1}", err),
    }
}

fn tr_format_text(spec: &str) -> String {
    let eng = pa::format_text(spec);
    if i18n::current_locale() == "en" {
        return eng;
    }
    if eng == "unknown" {
        return tr_tpl("unknown", "невідомо").into();
    }
    let ch_unit = format!(" {}, ", tr_tpl("channel", "кан."));
    let bit_unit = format!(" {}, ", tr_tpl("bit", "біт"));
    let hz_unit = format!(" {}", tr_tpl("Hz", "Гц"));
    if let Some((main_part, tail)) = eng.split_once(" (") {
        let q = tail.trim_end_matches(')');
        let q_tr = match q {
            "CD Quality" => tr_tpl("CD Quality", "Якість CD"),
            "DVD Quality" => tr_tpl("DVD Quality", "Якість DVD"),
            "Studio Quality" => tr_tpl("Studio Quality", "Студійна якість"),
            other => other,
        };
        let m_tr = main_part
            .replace(" channel, ", &ch_unit)
            .replace(" bit, ", &bit_unit)
            .replace(" Hz", &hz_unit);
        return format!("{m_tr} ({q_tr})");
    }
    eng.replace(" channel, ", &ch_unit)
        .replace(" bit, ", &bit_unit)
        .replace(" Hz", &hz_unit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropsHit {
    Tab(PropsTab),
    DevMgrProps,
    PortCombo,
    ProfileCombo,
    UsageCombo,
    MasterSlider,
    VolEdit,
    MuteBtn,
    BalanceBtn,
    BalanceSlider(usize),
    AdvTestBtn,
    ListenCheck,
    ThroughCombo,
    OkBtn,
    CancelBtn,
    ApplyBtn,
}

#[derive(Debug, Clone)]
pub struct PropsState {
    pub device_key: String,
    pub direction: Direction,
    pub card_name: Option<String>,
    pub title: String,
    pub tab: PropsTab,
    pub dirty: HashSet<&'static str>,
    pub gone: bool,
    pub message: String,
    pub applied: usize,
    pub selected_port: String,
    pub selected_profile: String,
    pub usage_enabled: bool,
    pub slider_val: i32,
    pub real_levels: Vec<i32>,
    pub vol_text: String,
    pub vol_focused: bool,
    pub muted: bool,
    pub balance_open: bool,
    pub dragging_master: bool,
    pub dragging_chan: Option<usize>,
    pub listen_checked: bool,
    pub through_sink: String,
    pub hover_hit: Option<PropsHit>,
    pub pressed_hit: Option<PropsHit>,
}

impl PropsState {
    pub fn from_device(dev: &pa::Device, snap: &Snapshot) -> Self {
        let card = dev.card_name.as_ref().and_then(|cn| snap.cards.get(cn));
        let real_levels: Vec<i32> = if dev.channels.is_empty() {
            vec![dev.volume()]
        } else {
            dev.channels.iter().map(|(_, v)| *v).collect()
        };
        let vol = dev.volume();
        let active_prof = card.map(|c| c.active_profile.clone()).unwrap_or_default();
        let usage_on = card
            .map(|c| c.has(dev.direction, Some(&active_prof)))
            .unwrap_or(!dev.disabled);
        let lb = snap.loopback(&dev.name);
        let listen_checked = lb.is_some();
        let through_sink = lb
            .and_then(|m| pa::arg_value(&m.argument, "sink"))
            .unwrap_or_default();
        Self {
            device_key: dev.key(),
            direction: dev.direction,
            card_name: dev.card_name.clone(),
            title: dev.title(&snap.cards),
            tab: PropsTab::General,
            dirty: HashSet::new(),
            gone: false,
            message: String::new(),
            applied: 0,
            selected_port: dev.active_port.clone(),
            selected_profile: active_prof,
            usage_enabled: usage_on,
            slider_val: vol.clamp(0, 100),
            real_levels,
            vol_text: vol.to_string(),
            vol_focused: false,
            muted: dev.mute,
            balance_open: false,
            dragging_master: false,
            dragging_chan: None,
            listen_checked,
            through_sink,
            hover_hit: None,
            pressed_hit: None,
        }
    }

    pub fn visible_tabs(&self, dev: Option<&pa::Device>) -> Vec<PropsTab> {
        let Some(d) = dev else {
            return vec![PropsTab::General];
        };
        if d.disabled {
            return vec![PropsTab::General];
        }
        let mut t = vec![PropsTab::General, PropsTab::Levels, PropsTab::Advanced];
        if d.direction == Direction::Recording {
            t.push(PropsTab::Listen);
        }
        t
    }

    pub fn balanced_for_master(&self, master: i32) -> Vec<i32> {
        let top = self.real_levels.iter().copied().max().unwrap_or(0);
        if self.real_levels.is_empty() {
            return vec![master];
        }
        if top <= 0 {
            return vec![master; self.real_levels.len()];
        }
        self.real_levels
            .iter()
            .map(|&x| ((x as f64) * (master as f64) / (top as f64)).round() as i32)
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct PropsLayout {
    pub hits: Vec<(HitRect, PropsHit)>,
    pub master_slider_rect: Option<HitRect>,
    pub chan_slider_rects: Vec<(usize, HitRect)>,
    pub port_combo_rect: Option<HitRect>,
    pub profile_combo_rect: Option<HitRect>,
    pub usage_combo_rect: Option<HitRect>,
    pub through_combo_rect: Option<HitRect>,
}

impl PropsLayout {
    pub fn hit_test(&self, px: i32, py: i32) -> Option<PropsHit> {
        for (r, h) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(*h);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Fast Anti-Aliased Geometry & Typography Primitives
// ---------------------------------------------------------------------------

#[inline]
fn s(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_px_bgra(buf: &mut [u8], stride: usize, px: i32, py: i32, bw: i32, bh: i32, rgb: Rgb, a: u32) {
    if px < 0 || py < 0 || px >= bw || py >= bh || a == 0 {
        return;
    }
    let off = ((py as usize) * stride + px as usize) * 4;
    if a >= 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
    } else {
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    }
    buf[off + 3] = 255;
}

fn fill_box(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r_in: i32, rgb: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r_in.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        surf.fill_rect(x, y, w, h, rgb);
    } else {
        math_ui::fill_squircle_rect(surf, x, y, w, h, r, SQUIRCLE_N, rgb);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_box(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r_in: i32, thick: i32, rgb: Rgb) {
    if w <= 0 || h <= 0 || thick <= 0 {
        return;
    }
    let r = r_in.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        surf.stroke_rect(x, y, w, h, thick, rgb);
    } else {
        math_ui::stroke_squircle_rect(surf, x, y, w, h, r, thick, SQUIRCLE_N, rgb);
    }
}

/// Elevated Titanium Neon card: smooth squircle in Modern, razor-sharp 0px in Classic.
#[allow(clippy::too_many_arguments)]
fn draw_surface_card(
    surf: &mut ShmSurface,
    rect: HitRect,
    bg: Rgb,
    border: Rgb,
    border_w: i32,
    pal: &Palette,
    scale: f32,
) {
    let r = pal.radius(pal.tok.r_card, rect.w, rect.h, scale);
    let bw = border_w.max(1);
    fill_box(surf, rect.x, rect.y, rect.w, rect.h, r, bg);
    stroke_box(surf, rect.x, rect.y, rect.w, rect.h, r, bw, border);
}

/// Crisp NFUA 5.0 3px accent left-stripe section header (personalize.rs benchmark).
#[allow(clippy::too_many_arguments)]
fn draw_section_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    title: &str,
    pal: &Palette,
    scale: f32,
) -> i32 {
    let bar_w = s(3, scale).max(2);
    let bar_gap = s(8, scale);
    let (asc, _desc, lh) = text.line_metrics(11.5, scale, FontRole::UiBold);
    let bar_h = (lh - s(3, scale)).max(s(11, scale));
    let bar_y = y + (lh - bar_h) / 2;
    let bar_r = pal.radius(bar_w, bar_w, bar_h, scale);
    fill_box(surf, x, bar_y, bar_w, bar_h, bar_r, pal.accent);
    let tx = x + bar_w + bar_gap;
    let shown = elide_text(text, title, (max_w - bar_w - bar_gap).max(20), 11.5, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        tx,
        y + asc,
        x + max_w,
        &shown,
        11.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    lh
}

fn fill_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = ((cx - r).floor() as i32 - 1).max(0);
    let y0 = ((cy - r).floor() as i32 - 1).max(0);
    let x1 = ((cx + r).ceil() as i32 + 1).min(bw - 1);
    let y1 = ((cy + r).ceil() as i32 + 1).min(bh - 1);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..=y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let d = dx.hypot(dy) - r;
            if d < 0.75 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u32;
                blend_px_bgra(buf, stride, px, py, bw, bh, rgb, a);
            }
        }
    }
}

fn stroke_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, thick: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let hw = thick * 0.5;
    let x0 = ((cx - r - hw).floor() as i32 - 1).max(0);
    let y0 = ((cy - r - hw).floor() as i32 - 1).max(0);
    let x1 = ((cx + r + hw).ceil() as i32 + 1).min(bw - 1);
    let y1 = ((cy + r + hw).ceil() as i32 + 1).min(bh - 1);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..=y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let d = (dx.hypot(dy) - r).abs() - hw;
            if d < 0.75 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u32;
                blend_px_bgra(buf, stride, px, py, bw, bh, rgb, a);
            }
        }
    }
}

fn elide_text(text: &mut TextEngine, s_in: &str, max_w: i32, pt: f32, scale: f32, role: FontRole) -> String {
    if max_w <= 0 || text.measure_width(s_in, pt, scale, role) <= max_w {
        return s_in.to_string();
    }
    let ell = "...";
    let ell_w = text.measure_width(ell, pt, scale, role);
    if ell_w >= max_w {
        return String::new();
    }
    let mut out = String::new();
    for ch in s_in.chars() {
        let mut cand = out.clone();
        cand.push(ch);
        if text.measure_width(&cand, pt, scale, role) + ell_w > max_w {
            break;
        }
        out = cand;
    }
    out.push_str(ell);
    out
}

fn wrap_lines(text: &mut TextEngine, src: &str, max_w: i32, pt: f32, scale: f32, role: FontRole) -> Vec<String> {
    let mut lines = Vec::new();
    for para in src.split('\n') {
        if para.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty() && text.measure_width(&cand, pt, scale, role) > max_w {
                lines.push(cur);
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    src: &str,
    pt: f32,
    scale: f32,
    col: Rgb,
) -> i32 {
    let (asc, _desc, lh) = text.line_metrics(pt, scale, FontRole::UiRegular);
    let step = lh.max(s(16, scale));
    let lines = wrap_lines(text, src, max_w, pt, scale, FontRole::UiRegular);
    let mut cy = y;
    for ln in &lines {
        if !ln.is_empty() {
            surf.draw_text(
                text,
                x,
                cy + asc,
                x + max_w + s(4, scale),
                ln,
                pt,
                scale,
                FontRole::UiRegular,
                col,
            );
        }
        cy += step;
    }
    cy
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PillStyle {
    Primary,
    Secondary,
    Emerald,
    Danger,
    Ghost,
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: HitRect,
    label: &str,
    pal: &Palette,
    scale: f32,
    style: PillStyle,
    enabled: bool,
    hovered: bool,
    pressed: bool,
) {
    let px1 = s(1, scale).max(1);
    let rx = pal.radius(8, rect.w, rect.h, scale);
    let (bg, border, fg) = if !enabled {
        (pal.surface_alt, pal.border, pal.text_disabled)
    } else {
        match style {
            PillStyle::Primary => {
                let bg = if pressed || hovered { pal.accent_hover } else { pal.accent };
                (bg, bg, pal.accent_ink)
            }
            PillStyle::Emerald => {
                let bg = if pressed {
                    pal.emerald_border
                } else {
                    pal.emerald_bg
                };
                let fg = if pressed {
                    nfua_common_rs::theme::contrast_ink(bg)
                } else {
                    pal.emerald
                };
                (bg, pal.emerald_border, fg)
            }
            PillStyle::Danger => {
                (pal.danger_bg, pal.danger_border, pal.danger)
            }
            PillStyle::Secondary => {
                let bg = if pressed {
                    pal.pill_pressed
                } else if hovered {
                    pal.pill_hover
                } else {
                    pal.pill_bg
                };
                let bdr = if hovered || pressed { pal.border_strong } else { pal.border };
                (bg, bdr, pal.text)
            }
            PillStyle::Ghost => {
                let bg = if pressed {
                    pal.pill_pressed
                } else if hovered {
                    pal.pill_bg
                } else {
                    pal.card
                };
                let bdr = if hovered || pressed { pal.border_strong } else { pal.border };
                (bg, bdr, if hovered { pal.text } else { pal.text_muted })
            }
        }
    };

    fill_box(surf, rect.x, rect.y, rect.w, rect.h, rx, bg);
    if !matches!(style, PillStyle::Primary) || !enabled {
        stroke_box(surf, rect.x, rect.y, rect.w, rect.h, rx, px1, border);
    }

    let pt = 11.0;
    let role = if matches!(style, PillStyle::Primary | PillStyle::Emerald) && enabled {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let shown = elide_text(text, label, (rect.w - s(10, scale)).max(8), pt, scale, role);
    let tw = text.measure_width(&shown, pt, scale, role);
    let tx = rect.x + ((rect.w - tw) / 2).max(s(4, scale));
    let ty = text.optical_baseline_y(rect.y, rect.h, pt, scale, role);
    surf.draw_text(
        text,
        tx,
        ty,
        rect.x + rect.w - s(4, scale),
        &shown,
        pt,
        scale,
        role,
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    pal: &Palette,
    scale: f32,
) -> i32 {
    let pt = 9.5;
    let tw = text.measure_width(label, pt, scale, FontRole::UiBold);
    let pad_x = s(7, scale);
    let h = s(18, scale);
    let w = tw + 2 * pad_x;
    let rx = pal.pill_radius(w, h, scale);
    let px1 = s(1, scale).max(1);
    fill_box(surf, x, y, w, h, rx, bg);
    stroke_box(surf, x, y, w, h, rx, px1, border);
    let tx = x + (w - tw) / 2;
    let ty = text.optical_baseline_y(y, h, pt, scale, FontRole::UiBold);
    surf.draw_text(text, tx, ty, x + w - pad_x + 2, label, pt, scale, FontRole::UiBold, fg);
    w
}

fn draw_chevron_down(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let arm = s(4, scale).max(3);
    let thick = (1.3 * scale).round().max(1.0) as i32;
    for i in 0..=arm {
        surf.fill_rect(cx - arm + i, cy - arm / 2 + i, thick, thick, col);
        surf.fill_rect(cx + arm - i, cy - arm / 2 + i, thick, thick, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_combobox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: HitRect,
    value: &str,
    pal: &Palette,
    scale: f32,
    enabled: bool,
    hovered: bool,
) {
    let px1 = s(1, scale).max(1);
    let rx = pal.radius(pal.tok.r_input, rect.w, rect.h, scale);
    let bg = if enabled {
        if hovered { pal.pill_hover } else { pal.field }
    } else {
        pal.surface_alt
    };
    let border = if !enabled {
        pal.border
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    let fg = if enabled { pal.text } else { pal.text_disabled };
    fill_box(surf, rect.x, rect.y, rect.w, rect.h, rx, bg);
    stroke_box(surf, rect.x, rect.y, rect.w, rect.h, rx, px1, border);
    let arrow_w = s(22, scale);
    let pad_l = s(9, scale);
    let max_tw = (rect.w - pad_l - arrow_w - s(2, scale)).max(8);
    let shown = elide_text(text, value, max_tw, 11.5, scale, FontRole::UiRegular);
    let ty = text.optical_baseline_y(rect.y, rect.h, 11.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        rect.x + pad_l,
        ty,
        rect.x + rect.w - arrow_w,
        &shown,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    let chev_col = if enabled { pal.text_muted } else { pal.text_disabled };
    draw_chevron_down(
        surf,
        rect.x + rect.w - arrow_w / 2,
        rect.y + rect.h / 2,
        scale,
        chev_col,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_line_edit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: HitRect,
    value: &str,
    pal: &Palette,
    scale: f32,
    read_only: bool,
    enabled: bool,
    focused: bool,
    centered: bool,
) {
    let px1 = s(1, scale).max(1);
    let rx = pal.radius(pal.tok.r_input, rect.w, rect.h, scale);
    let bg = if !enabled || read_only { pal.surface_alt } else { pal.field };
    let border = if !enabled {
        pal.border
    } else if focused {
        pal.accent
    } else {
        pal.field_border
    };
    let fg = if enabled { pal.text } else { pal.text_disabled };
    fill_box(surf, rect.x, rect.y, rect.w, rect.h, rx, bg);
    stroke_box(surf, rect.x, rect.y, rect.w, rect.h, rx, px1, border);
    let pad = s(8, scale);
    let shown = elide_text(text, value, rect.w - 2 * pad, 11.5, scale, FontRole::UiRegular);
    let ty = text.optical_baseline_y(rect.y, rect.h, 11.5, scale, FontRole::UiRegular);
    let tw = text.measure_width(&shown, 11.5, scale, FontRole::UiRegular);
    let tx = if centered {
        rect.x + ((rect.w - tw) / 2).max(s(2, scale))
    } else {
        rect.x + pad
    };
    surf.draw_text(
        text,
        tx,
        ty,
        rect.x + rect.w - s(3, scale),
        &shown,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    if focused && enabled && !read_only {
        let cx = (tx + tw + s(1, scale)).min(rect.x + rect.w - s(4, scale));
        surf.fill_rect(cx, rect.y + s(5, scale), px1, rect.h - s(10, scale), fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) -> HitRect {
    let px1 = s(1, scale).max(1);
    let bsz = s(16, scale);
    let rx = pal.radius(4, bsz, bsz, scale);
    let row_h = s(22, scale).max(bsz);
    let by = y + (row_h - bsz) / 2;
    if !enabled {
        fill_box(surf, x, by, bsz, bsz, rx, pal.surface_alt);
        stroke_box(surf, x, by, bsz, bsz, rx, px1, pal.border);
    } else if checked {
        fill_box(surf, x, by, bsz, bsz, rx, pal.accent);
        let t = s(1, scale).max(1) + if scale >= 1.5 { 1 } else { 0 };
        let cx = x + (bsz as f32 * 0.40).round() as i32;
        let cy = by + (bsz as f32 * 0.68).round() as i32;
        let leg1 = (bsz as f32 * 0.20).round() as i32;
        let leg2 = (bsz as f32 * 0.40).round() as i32;
        for i in 0..=leg1 {
            surf.fill_rect(cx - i, cy - i, t, t, pal.accent_ink);
        }
        for i in 0..=leg2 {
            surf.fill_rect(cx + i, cy - i, t, t, pal.accent_ink);
        }
    } else {
        fill_box(surf, x, by, bsz, bsz, rx, pal.field);
        stroke_box(
            surf,
            x,
            by,
            bsz,
            bsz,
            rx,
            px1,
            if hovered { pal.accent } else { pal.field_border },
        );
    }
    let lx = x + bsz + s(8, scale);
    let ty = text.optical_baseline_y(y, row_h, 11.5, scale, FontRole::UiRegular);
    let fg = if enabled { pal.text } else { pal.text_disabled };
    let tw = text.measure_width(label, 11.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        lx,
        ty,
        lx + tw + s(8, scale),
        label,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    HitRect::new(x, y, bsz + s(8, scale) + tw + s(4, scale), row_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    pal: &Palette,
    scale: f32,
) -> HitRect {
    let dsz = s(16, scale);
    let row_h = s(22, scale).max(dsz);
    let cx = x as f32 + dsz as f32 * 0.5;
    let cy = y as f32 + row_h as f32 * 0.5;
    let r = dsz as f32 * 0.46;
    let sw = (1.25 * scale).max(1.0);
    if !enabled {
        fill_circle_aa(surf, cx, cy, r, pal.surface_alt);
        stroke_circle_aa(surf, cx, cy, r, sw, pal.border);
    } else if checked {
        fill_circle_aa(surf, cx, cy, r, pal.field);
        stroke_circle_aa(surf, cx, cy, r, (1.6 * scale).max(1.4), pal.accent);
        fill_circle_aa(surf, cx, cy, r * 0.48, pal.accent);
    } else {
        fill_circle_aa(surf, cx, cy, r, pal.field);
        stroke_circle_aa(surf, cx, cy, r, sw, pal.field_border);
    }
    let lx = x + dsz + s(8, scale);
    let ty = text.optical_baseline_y(y, row_h, 11.5, scale, FontRole::UiRegular);
    let fg = if enabled { pal.text } else { pal.text_disabled };
    let tw = text.measure_width(label, 11.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        lx,
        ty,
        lx + tw + s(8, scale),
        label,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    HitRect::new(x, y, dsz + s(8, scale) + tw + s(4, scale), row_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_slider(
    surf: &mut ShmSurface,
    rect: HitRect,
    value: i32,
    pal: &Palette,
    scale: f32,
    enabled: bool,
    muted: bool,
    hovered: bool,
    compact: bool,
) {
    let v = value.clamp(0, 100);
    let thumb_r = if compact {
        ((if hovered { 5.5 } else { 4.8 }) * scale).max(4.0)
    } else {
        ((if hovered { 6.8 } else { 5.8 }) * scale).max(5.0)
    };
    let pad = s(6, scale).max(thumb_r.ceil() as i32);
    let track_x = rect.x + pad;
    let track_w = (rect.w - 2 * pad).max(4);
    let track_h = s(if compact { 4 } else { 5 }, scale).max(3);
    let track_y = rect.y + (rect.h - track_h) / 2;
    let track_rx = pal.radius(track_h, track_w, track_h, scale);

    fill_box(surf, track_x, track_y, track_w, track_h, track_rx, pal.slider_track);

    let frac = v as f32 / 100.0;
    let fill_w = (track_w as f32 * frac).round() as i32;
    let fill_col = if !enabled {
        pal.text_disabled
    } else if muted {
        pal.text_muted
    } else {
        pal.accent
    };
    if fill_w > 0 {
        fill_box(surf, track_x, track_y, fill_w.min(track_w), track_h, track_rx, fill_col);
    }

    let cx = (track_x as f32 + track_w as f32 * frac)
        .clamp(track_x as f32, (track_x + track_w) as f32);
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let ring_w = (1.5 * scale).max(1.0);
    let thumb_col = if !enabled {
        pal.text_disabled
    } else if muted {
        pal.text_muted
    } else if hovered {
        pal.accent_hover
    } else {
        pal.accent
    };
    fill_circle_aa(surf, cx, cy, thumb_r + ring_w, pal.slider_thumb_ring);
    fill_circle_aa(surf, cx, cy, thumb_r, thumb_col);
}

pub fn slider_value_from_x(rect: HitRect, px: i32, scale: f32) -> i32 {
    let pad = s(6, scale).max(4);
    let track_x = rect.x + pad;
    let track_w = (rect.w - 2 * pad).max(1);
    let frac = ((px - track_x) as f32 / track_w as f32).clamp(0.0, 1.0);
    (frac * 100.0).round() as i32
}

/// Crisp segmented peak level meter bar with distinct emerald / amber / danger zones.
#[allow(clippy::too_many_arguments)]
fn draw_vu_bar(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, level: f32, pal: &Palette, scale: f32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let segs: i32 = 28;
    let gap = s(2, scale).max(1);
    let total_gaps = (segs - 1) * gap;
    if w < segs * 2 + total_gaps {
        let rx = pal.radius(2, w, h, scale);
        fill_box(surf, x, y, w, h, rx, pal.vu_track);
        let fill_w = (w as f32 * level.clamp(0.0, 1.0)).round() as i32;
        if fill_w > 1 {
            fill_box(surf, x, y, fill_w, h, rx, pal.emerald);
        }
        return;
    }

    let usable_w = w - total_gaps;
    let lv = level.clamp(0.0, 1.0);
    let lit = if lv <= 0.005 {
        0
    } else {
        ((lv * segs as f32).ceil() as i32).clamp(1, segs)
    };
    for i in 0..segs {
        let sx = x + i * usable_w / segs + i * gap;
        let next_x = x + (i + 1) * usable_w / segs + i * gap;
        let sw = (next_x - sx).max(1);
        let sr = pal.radius(1, sw, h, scale);
        let col = if i >= lit {
            pal.vu_track
        } else if i * 100 >= segs * 88 {
            pal.danger
        } else if i * 100 >= segs * 70 {
            pal.amber
        } else {
            pal.emerald
        };
        fill_box(surf, sx, y, sw, h, sr, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll: i32,
    content_h: i32,
    view_h: i32,
    pal: &Palette,
    scale: f32,
    hovered: bool,
) -> Option<VScrollbar> {
    let min_hit_w = (14.0 * scale).round() as i32;
    let sb = VScrollbar::compute(
        x,
        y,
        w,
        h,
        view_h,
        content_h,
        scroll,
        s(28, scale),
        min_hit_w,
    )?;
    surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
    let pad = s(2, scale).max(1);
    let tw = (sb.track_w - 2 * pad).max(4);
    let col = if hovered {
        pal.scroll_handle_hover
    } else {
        pal.scroll_handle
    };
    let tr = pal.radius(999, tw, sb.thumb_h, scale);
    fill_box(surf, sb.track_x + pad, sb.thumb_y, tw, sb.thumb_h, tr, col);
    Some(sb)
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_pills<T: Copy + PartialEq, S: AsRef<str>>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    items: &[(T, S, i32)], // (id, label, min_logical_w)
    active: T,
    hovered: Option<T>,
    tray_x: i32,
    tray_y: i32,
    tray_h: i32,
    pal: &Palette,
    scale: f32,
) -> (HitRect, Vec<(HitRect, T)>) {
    let px1 = s(1, scale).max(1);
    let pad = s(3, scale);
    let gap = s(2, scale);
    let pill_h = (tray_h - 2 * pad).max(s(22, scale));
    let pill_y = tray_y + pad;

    let mut widths = Vec::with_capacity(items.len());
    let mut total_w = 2 * pad;
    for (i, (_, lbl, min_lw)) in items.iter().enumerate() {
        let tw = text.measure_width(lbl.as_ref(), 11.0, scale, FontRole::UiBold);
        let pw = s(*min_lw, scale).max(tw + s(16, scale));
        widths.push(pw);
        total_w += pw;
        if i + 1 < items.len() {
            total_w += gap;
        }
    }

    let tray_r = HitRect::new(tray_x, tray_y, total_w, tray_h);
    let tray_rad = pal.radius(10, tray_r.w, tray_r.h, scale);
    fill_box(surf, tray_r.x, tray_r.y, tray_r.w, tray_r.h, tray_rad, pal.surface_alt);
    stroke_box(surf, tray_r.x, tray_r.y, tray_r.w, tray_r.h, tray_rad, px1, pal.border);

    let mut cx = tray_x + pad;
    let mut out = Vec::with_capacity(items.len());

    for ((id, lbl, _), &pw) in items.iter().zip(widths.iter()) {
        let pr = HitRect::new(cx, pill_y, pw, pill_h);
        let prad = pal.radius(7, pr.w, pr.h, scale);
        let is_act = *id == active;
        let is_hov = !is_act && hovered == Some(*id);
        let role = if is_act { FontRole::UiBold } else { FontRole::UiRegular };
        if is_act {
            fill_box(surf, pr.x, pr.y, pr.w, pr.h, prad, pal.accent);
        } else if is_hov {
            fill_box(surf, pr.x, pr.y, pr.w, pr.h, prad, pal.pill_hover);
        }
        let fg = if is_act {
            pal.accent_ink
        } else if is_hov {
            pal.text
        } else {
            pal.text_muted
        };
        let label_s = lbl.as_ref();
        let tw = text.measure_width(label_s, 11.0, scale, role);
        let tx = pr.x + ((pr.w - tw) / 2).max(s(4, scale));
        let ty = text.optical_baseline_y(pr.y, pr.h, 11.0, scale, role);
        surf.draw_text(text, tx, ty, pr.x + pr.w - s(4, scale), label_s, 11.0, scale, role, fg);
        out.push((pr, *id));
        cx += pw + gap;
    }

    (tray_r, out)
}

#[allow(clippy::too_many_arguments)]
fn draw_filter_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    active: bool,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) -> HitRect {
    let pt = 10.0;
    let h = s(22, scale);
    let pad_l = s(9, scale);
    let pad_r = s(9, scale);
    let dot_d = s(6, scale);
    let tw = text.measure_width(label, pt, scale, FontRole::UiRegular);
    let w = pad_l + dot_d + s(6, scale) + tw + pad_r;
    let rx = pal.pill_radius(w, h, scale);
    let px1 = s(1, scale).max(1);

    let (bg, border, fg, dot_col) = if active {
        (
            if hovered { pal.pill_hover } else { pal.card },
            if hovered { pal.accent } else { pal.border_strong },
            pal.text,
            pal.emerald,
        )
    } else {
        (
            if hovered { pal.pill_bg } else { pal.surface_alt },
            pal.border,
            pal.text_muted,
            pal.text_disabled,
        )
    };
    fill_box(surf, x, y, w, h, rx, bg);
    stroke_box(surf, x, y, w, h, rx, px1, border);
    if pal.is_modern() {
        fill_circle_aa(
            surf,
            x as f32 + pad_l as f32 + dot_d as f32 * 0.5,
            y as f32 + h as f32 * 0.5,
            dot_d as f32 * 0.5,
            dot_col,
        );
    } else {
        surf.fill_rect(x + pad_l, y + (h - dot_d) / 2, dot_d, dot_d, dot_col);
    }
    let ty = text.optical_baseline_y(y, h, pt, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + pad_l + dot_d + s(6, scale),
        ty,
        x + w - s(4, scale),
        label,
        pt,
        scale,
        FontRole::UiRegular,
        fg,
    );
    HitRect::new(x, y, w, h)
}

/// Resolves the device targeted by the bottom action bar (`Set Default`, `Properties`, `Configure`):
/// prefers the explicitly selected row on `dir`, otherwise falls back to the active default or first device.
pub fn effective_selected_device<'a>(
    state: &MainViewState,
    snap: &'a Snapshot,
    dir: Direction,
    settings: &SoundSettings,
) -> Option<(usize, &'a pa::Device)> {
    let shown = shown_devices(snap, dir, settings);
    if let Some(sel) = state.selected_key(dir) {
        if let Some(hit) = shown.iter().enumerate().find(|(_, d)| d.key() == sel) {
            return Some((hit.0, *hit.1));
        }
    }
    shown
        .iter()
        .enumerate()
        .find(|(_, d)| d.default)
        .or_else(|| shown.iter().enumerate().next())
        .map(|(i, d)| (i, *d))
}

// ---------------------------------------------------------------------------
// Device Filtering & Subtitle Helpers
// ---------------------------------------------------------------------------

pub fn shown_devices<'a>(
    snap: &'a Snapshot,
    dir: Direction,
    settings: &SoundSettings,
) -> Vec<&'a pa::Device> {
    snap.devices(dir)
        .iter()
        .filter(|d| {
            if d.disabled && !settings.show_disabled {
                return false;
            }
            if d.unplugged() && !settings.show_disconnected {
                return false;
            }
            true
        })
        .collect()
}

fn device_subtitle(dev: &pa::Device, snap: &Snapshot) -> String {
    let ctrl = dev.controller(&snap.cards);
    let port_desc = dev
        .port(None)
        .map(|p| p.description.as_str())
        .filter(|s| !s.is_empty());
    match port_desc {
        Some(pd) if !ctrl.eq_ignore_ascii_case(pd) => format!("{ctrl} \u{00b7} {pd}"),
        _ => ctrl,
    }
}

// ---------------------------------------------------------------------------
// Main Audio Center Renderer
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn render_main_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SoundIconCache,
    state: &MainViewState,
    snap: Option<&Snapshot>,
    settings: &SoundSettings,
    scheme_model: &SchemeModel,
    devmgr_available: bool,
    pal: &Palette,
    scale: f32,
) -> MainLayout {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let px1 = s(1, scale).max(1);
    let mut layout = MainLayout::default();

    surf.clear(pal.canvas);

    // -----------------------------------------------------------------------
    // 1. Sleek Top Header & Segmented Pill Navigation Bar
    // -----------------------------------------------------------------------
    let header_h = s(58, scale);
    surf.fill_rect(0, 0, w, header_h, pal.header);
    surf.fill_rect(0, header_h - px1, w, px1, pal.border);
    layout.hits.push((HitRect::new(0, 0, w, header_h), MainHit::TabBarBg));

    // Left brand mark (strict 90-deg NFUA 3x3 sharp squares) + title
    let logo_sz = s(18, scale);
    let logo_x = s(16, scale);
    let logo_y = (header_h - logo_sz) / 2;
    surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

    let title_x = logo_x + logo_sz + s(10, scale);
    let title_y = text.optical_baseline_y(0, header_h, 14.0, scale, FontRole::UiBold);
    let app_title = tr_sound("Audio Center");

    // Right-aligned 5-pill segmented navigation bar
    let nav_spec = [
        (MainTab::Playback, tr_sound("Playback"), 68),
        (MainTab::Recording, tr_sound("Recording"), 74),
        (MainTab::Mixer, tr_sound("Mixer"), 56),
        (MainTab::Profiles, tr_sound("Profiles"), 64),
        (MainTab::Sounds, tr_sound("Sounds"), 62),
    ];
    let pad = s(3, scale);
    let gap = s(2, scale);
    let mut nav_total_w = 2 * pad;
    for (i, (_, lbl, min_lw)) in nav_spec.iter().enumerate() {
        let tw = text.measure_width(lbl.as_ref(), 11.0, scale, FontRole::UiBold);
        nav_total_w += s(*min_lw, scale).max(tw + s(16, scale));
        if i + 1 < nav_spec.len() {
            nav_total_w += gap;
        }
    }
    let tray_h = s(34, scale);
    let tray_y = (header_h - tray_h) / 2;
    let tray_x = (w - s(16, scale) - nav_total_w).max(title_x + s(48, scale));
    let title_max_x = (tray_x - s(10, scale)).max(title_x);
    let title_el = elide_text(text, &app_title, (title_max_x - title_x).max(0), 14.0, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        title_x,
        title_y,
        title_max_x,
        &title_el,
        14.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let hov_tab = match state.hover_hit {
        Some(MainHit::Tab(t)) => Some(t),
        _ => None,
    };
    let (_, tab_rects) = draw_segmented_pills(
        surf,
        text,
        &nav_spec,
        state.tab,
        hov_tab,
        tray_x,
        tray_y,
        tray_h,
        pal,
        scale,
    );
    for (r, tid) in tab_rects {
        layout.hits.push((r, MainHit::Tab(tid)));
    }

    // -----------------------------------------------------------------------
    // 2. Content Body Region
    // -----------------------------------------------------------------------
    let footer_h = s(52, scale);
    let body_x = s(16, scale);
    let body_y = header_h + s(12, scale);
    let body_w = (w - s(32, scale)).max(100);
    let body_bottom = h - footer_h - s(10, scale);
    let body_h = (body_bottom - body_y).max(60);

    let (asc, desc, lh_raw) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let lh = lh_raw.max(s(16, scale));

    match state.tab {
        MainTab::Playback | MainTab::Recording => {
            let dir = state.tab.direction().unwrap();
            let devs = snap
                .map(|sn| shown_devices(sn, dir, settings))
                .unwrap_or_default();

            // Sub-header: section title + filter chips
            let sub_h = s(24, scale);
            let sec_label = if dir == Direction::Playback {
                tr_tpl("Playback Devices ({0})", "Пристрої відтворення ({0})")
                    .replace("{0}", &devs.len().to_string())
            } else {
                tr_tpl("Recording Devices ({0})", "Пристрої запису ({0})")
                    .replace("{0}", &devs.len().to_string())
            };

            // Right-aligned filter chips
            let dis_lbl = tr_sound("Show Disabled");
            let unp_lbl = tr_sound("Show Disconnected");
            let unp_w = s(8 + 6 + 6 + 9, scale)
                + text.measure_width(&unp_lbl, 10.0, scale, FontRole::UiRegular);
            let dis_w = s(8 + 6 + 6 + 9, scale)
                + text.measure_width(&dis_lbl, 10.0, scale, FontRole::UiRegular);
            let unp_x = body_x + body_w - unp_w;
            let dis_x = unp_x - s(8, scale) - dis_w;
            draw_section_header(
                surf,
                text,
                body_x,
                body_y + s(3, scale),
                (dis_x - s(8, scale) - body_x).max(body_w / 3),
                &sec_label,
                pal,
                scale,
            );
            let chip_y = body_y + (sub_h - s(22, scale)) / 2;
            let r_dis = draw_filter_chip(
                surf,
                text,
                dis_x,
                chip_y,
                &dis_lbl,
                settings.show_disabled,
                state.hover_hit == Some(MainHit::ToggleShowDisabled),
                pal,
                scale,
            );
            let r_unp = draw_filter_chip(
                surf,
                text,
                unp_x,
                chip_y,
                &unp_lbl,
                settings.show_disconnected,
                state.hover_hit == Some(MainHit::ToggleShowDisconnected),
                pal,
                scale,
            );
            layout.hits.push((r_dis, MainHit::ToggleShowDisabled));
            layout.hits.push((r_unp, MainHit::ToggleShowDisconnected));

            // Scrollable cards viewport (reserve bottom option card on Playback tab for BT A2DP lock)
            let bt_card_h = if dir == Direction::Playback { s(40, scale) } else { 0 };
            let bt_gap = if dir == Direction::Playback { s(10, scale) } else { 0 };
            let list_y = body_y + sub_h + s(10, scale);
            let list_h = (body_bottom - list_y - bt_card_h - bt_gap).max(s(60, scale));
            let list_r = HitRect::new(body_x, list_y, body_w, list_h);
            layout.device_list_rect = Some(list_r);
            layout.hits.push((list_r, MainHit::DeviceListBg(dir)));

            let card_h = s(94, scale);
            let card_gap = s(10, scale);
            let stride = card_h + card_gap;
            let total_h = if devs.is_empty() {
                0
            } else {
                (devs.len() as i32) * stride - card_gap
            };
            let need_sb = total_h > list_h;
            let sb_w = if need_sb { s(12, scale) } else { 0 };
            let content_w = (body_w - sb_w - if need_sb { s(6, scale) } else { 0 }).max(100);
            let max_scroll = (total_h - list_h).max(0);
            layout.device_scroll_max = max_scroll;
            let scroll = match dir {
                Direction::Playback => state.scroll_playback,
                Direction::Recording => state.scroll_recording,
            }
            .clamp(0, max_scroll);

            if devs.is_empty() {
                let empty_h = s(110, scale).min(list_h);
                let ey = list_y + (list_h - empty_h) / 2;
                let er = HitRect::new(body_x, ey, content_w, empty_h);
                draw_surface_card(surf, er, pal.card, pal.border, px1, pal, scale);
                let msg = if let Some(ref err) = state.error {
                    tr_tpl(
                        "The sound server does not answer.\n{0}",
                        "Звуковий сервер не відповідає.\n{0}",
                    )
                    .replace("{0}", err)
                } else if snap.is_some() {
                    tr_sound("No audio devices match the current filters.").into_owned()
                } else {
                    tr_sound("Reading audio devices...").into_owned()
                };
                let lines = wrap_lines(text, &msg, content_w - s(32, scale), 12.0, scale, FontRole::UiRegular);
                let block_h = (lines.len() as i32) * lh;
                let mut cy = ey + (empty_h - block_h) / 2;
                for ln in &lines {
                    let tw = text.measure_width(ln, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        body_x + ((content_w - tw) / 2).max(s(12, scale)),
                        cy + asc,
                        body_x + content_w - s(12, scale),
                        ln,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );
                    cy += lh;
                }
            } else if let Some(sn) = snap {
                let sel_key = state.selected_key(dir);
                let tile_sz = s(44, scale);
                let icon_sz = s(28, scale) as u32;
                let lbl_def = tr_sound("\u{2713} Default");
                let lbl_setdef = tr_sound("Set Default");
                let lbl_unpl = tr_sound("Unplugged");
                let lbl_test = tr_sound("Test");
                let lbl_lon = tr_sound("Listen: On");
                let lbl_l = tr_sound("Listen");
                let lbl_props = tr_sound("Properties");
                let lbl_en = tr_sound("Enable");
                let lbl_dis = tr_sound("Disable");
                let col1_w = s(104, scale).max(
                    [&lbl_def, &lbl_setdef, &lbl_unpl, &lbl_test, &lbl_lon, &lbl_l]
                        .iter()
                        .map(|l| text.measure_width(l, 11.0, scale, FontRole::UiBold) + s(18, scale))
                        .max()
                        .unwrap_or(0),
                );
                let col2_w = s(78, scale).max(
                    [&lbl_props, &lbl_en, &lbl_dis]
                        .iter()
                        .map(|l| text.measure_width(l, 11.0, scale, FontRole::UiBold) + s(18, scale))
                        .max()
                        .unwrap_or(0),
                );
                let btn_gap = s(6, scale);
                let btn_h = s(26, scale);
                let right_w = col1_w + btn_gap + col2_w;
                let px2 = s(2, scale).max(2);
                let hov_card = state.hover_hit.and_then(|h| h.device_card());

                for (i, d) in devs.iter().enumerate() {
                    let cy = list_y + (i as i32) * stride - scroll;
                    if cy + card_h <= list_y || cy >= list_y + list_h {
                        continue;
                    }
                    // Draw clipped shell cleanly if partially visible at scroll viewport edges
                    if cy < list_y - s(2, scale) || cy + card_h > list_y + list_h + s(2, scale) {
                        let vis_y0 = cy.max(list_y);
                        let vis_y1 = (cy + card_h).min(list_y + list_h);
                        let cr = HitRect::new(body_x, vis_y0, content_w, vis_y1 - vis_y0);
                        surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.card);
                        surf.stroke_rect(cr.x, cr.y, cr.w, cr.h, px1, pal.border);
                        layout.hits.push((cr, MainHit::DeviceCard(dir, i)));
                        continue;
                    }

                    let key = d.key();
                    let is_sel = sel_key == Some(key.as_str());
                    let is_hov = hov_card == Some((dir, i));
                    let cr = HitRect::new(body_x, cy, content_w, card_h);
                    layout.hits.push((cr, MainHit::DeviceCard(dir, i)));

                    let card_bg = if is_sel {
                        pal.card_sel
                    } else if is_hov {
                        pal.card_hover
                    } else if d.default {
                        mix_rgb(pal.card, pal.accent, if pal.light { 0.04 } else { 0.08 })
                    } else if d.disabled {
                        pal.surface_alt
                    } else {
                        pal.card
                    };
                    let (card_bdr, bdr_w) = if is_sel {
                        (pal.accent, px2)
                    } else if d.default {
                        (mix_rgb(pal.border_strong, pal.accent, 0.55), px1)
                    } else if is_hov {
                        (pal.border_strong, px1)
                    } else {
                        (pal.border, px1)
                    };
                    draw_surface_card(surf, cr, card_bg, card_bdr, bdr_w, pal, scale);

                    // Accent left-indicator bar for the Default device
                    if d.default {
                        let bar_w = s(4, scale).max(3);
                        let bar_x = cr.x + s(5, scale);
                        let bar_y = cr.y + s(10, scale);
                        let bar_h = (cr.h - s(20, scale)).max(s(12, scale));
                        let bar_r = pal.radius(bar_w, bar_w, bar_h, scale);
                        fill_box(surf, bar_x, bar_y, bar_w, bar_h, bar_r, pal.accent);
                    }

                    // Left icon tile
                    let tile_x = cr.x + s(16, scale);
                    let tile_y = cr.y + (card_h - tile_sz) / 2;
                    let tile_r = pal.radius(pal.tok.r_tile, tile_sz, tile_sz, scale);
                    let tile_bg = if d.default { pal.accent_soft } else { pal.surface_alt };
                    let tile_bdr = if d.default {
                        mix_rgb(pal.border, pal.accent, 0.55)
                    } else {
                        pal.border
                    };
                    fill_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, tile_bg);
                    stroke_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, px1, tile_bdr);
                    let ic = icons.device(d.icon(), icon_sz, "");
                    surf.blit_icon(
                        tile_x + (tile_sz - icon_sz as i32) / 2,
                        tile_y + (tile_sz - icon_sz as i32) / 2,
                        ic,
                    );

                    // Right action buttons (2x2 sleek grid)
                    let right_x = cr.x + cr.w - s(14, scale) - right_w;
                    let row1_y = cr.y + s(15, scale);
                    let row2_y = cr.y + s(49, scale);

                    // Button 1: Set Default / ✓ Default / Enable
                    let sd_r = HitRect::new(right_x, row1_y, col1_w, btn_h);
                    if d.default {
                        draw_pill_button(
                            surf,
                            text,
                            sd_r,
                            &lbl_def,
                            pal,
                            scale,
                            PillStyle::Emerald,
                            true,
                            false,
                            false,
                        );
                    } else {
                        let can_def = !d.disabled && !d.unplugged();
                        draw_pill_button(
                            surf,
                            text,
                            sd_r,
                            if d.unplugged() { &lbl_unpl } else { &lbl_setdef },
                            pal,
                            scale,
                            PillStyle::Primary,
                            can_def,
                            state.hover_hit == Some(MainHit::CardSetDefault(dir, i)),
                            state.pressed_hit == Some(MainHit::CardSetDefault(dir, i)),
                        );
                        if can_def {
                            layout.hits.push((sd_r, MainHit::CardSetDefault(dir, i)));
                        }
                    }

                    // Button 2: Properties
                    let prop_r = HitRect::new(right_x + col1_w + btn_gap, row1_y, col2_w, btn_h);
                    draw_pill_button(
                        surf,
                        text,
                        prop_r,
                        &lbl_props,
                        pal,
                        scale,
                        PillStyle::Secondary,
                        true,
                        state.hover_hit == Some(MainHit::CardProperties(dir, i)),
                        state.pressed_hit == Some(MainHit::CardProperties(dir, i)),
                    );
                    layout.hits.push((prop_r, MainHit::CardProperties(dir, i)));

                    // Button 3: Test (Output) / Listen (Input)
                    let aux_r = HitRect::new(right_x, row2_y, col1_w, btn_h);
                    if dir == Direction::Playback {
                        let can_test = !d.disabled && !d.unplugged();
                        draw_pill_button(
                            surf,
                            text,
                            aux_r,
                            &lbl_test,
                            pal,
                            scale,
                            PillStyle::Secondary,
                            can_test,
                            state.hover_hit == Some(MainHit::CardTest(i)),
                            state.pressed_hit == Some(MainHit::CardTest(i)),
                        );
                        if can_test {
                            layout.hits.push((aux_r, MainHit::CardTest(i)));
                        }
                    } else {
                        let can_listen = !d.disabled && !d.unplugged();
                        let listening = can_listen && sn.loopback(&d.name).is_some();
                        draw_pill_button(
                            surf,
                            text,
                            aux_r,
                            if listening { &lbl_lon } else { &lbl_l },
                            pal,
                            scale,
                            if listening { PillStyle::Emerald } else { PillStyle::Secondary },
                            can_listen,
                            state.hover_hit == Some(MainHit::CardListenToggle(i)),
                            state.pressed_hit == Some(MainHit::CardListenToggle(i)),
                        );
                        if can_listen {
                            layout.hits.push((aux_r, MainHit::CardListenToggle(i)));
                        }
                    }

                    // Button 4: Disable / Enable (when card-backed)
                    let dis_r = HitRect::new(right_x + col1_w + btn_gap, row2_y, col2_w, btn_h);
                    let has_card = d.card_name.is_some();
                    draw_pill_button(
                        surf,
                        text,
                        dis_r,
                        if d.disabled { &lbl_en } else { &lbl_dis },
                        pal,
                        scale,
                        // The one Enable button of a disabled row stands out; it is not repeated
                        // in the Set Default slot (two buttons that hovered and pressed as one).
                        if d.disabled && has_card { PillStyle::Primary } else { PillStyle::Ghost },
                        has_card,
                        state.hover_hit == Some(MainHit::CardToggleEnable(dir, i)),
                        state.pressed_hit == Some(MainHit::CardToggleEnable(dir, i)),
                    );
                    if has_card {
                        layout.hits.push((dis_r, MainHit::CardToggleEnable(dir, i)));
                    }

                    // Middle section: Title + Badge, Subtitle, Inline Volume Slider + Mute + %, VU meter
                    let mid_x = tile_x + tile_sz + s(12, scale);
                    let mid_w = (right_x - s(16, scale) - mid_x).max(80);

                    // Line 1: Title + Status Badge
                    let badge_spec: Option<(Cow<'static, str>, Rgb, Rgb, Rgb)> = if d.default {
                        Some((tr_sound("Default"), pal.accent_soft, mix_rgb(pal.border, pal.accent, 0.55), pal.accent))
                    } else if d.disabled {
                        Some((tr_sound("Disabled"), pal.surface_alt, pal.border, pal.text_disabled))
                    } else if d.unplugged() {
                        Some((tr_sound("Unplugged"), pal.danger_bg, pal.danger_border, pal.danger))
                    } else {
                        None
                    };
                    let badge_reserve = badge_spec
                        .as_ref()
                        .map(|(lbl, _, _, _)| {
                            text.measure_width(lbl, 9.5, scale, FontRole::UiBold) + s(22, scale)
                        })
                        .unwrap_or(0);
                    let title_raw = d.title(&sn.cards);
                    let title_str = tr_sound(&title_raw);
                    let title_el = elide_text(
                        text,
                        &title_str,
                        (mid_w - badge_reserve).max(40),
                        12.5,
                        scale,
                        FontRole::UiBold,
                    );
                    let (asc_t, _desc_t, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
                    let title_col = if d.disabled { pal.text_disabled } else { pal.text };
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(12, scale) + asc_t,
                        mid_x + mid_w,
                        &title_el,
                        12.5,
                        scale,
                        FontRole::UiBold,
                        title_col,
                    );
                    if let Some((blbl, bbg, bbdr, bfg)) = badge_spec {
                        let tw_title = text.measure_width(&title_el, 12.5, scale, FontRole::UiBold);
                        let bx = (mid_x + tw_title + s(8, scale)).min(mid_x + mid_w - badge_reserve + s(8, scale));
                        draw_badge_pill(surf, text, bx, cr.y + s(11, scale), &blbl, bbg, bbdr, bfg, pal, scale);
                    }

                    // Line 2: Controller · Active Port subtitle
                    let sub_str = device_subtitle(d, sn);
                    let sub_el = elide_text(text, &sub_str, mid_w, 10.5, scale, FontRole::UiRegular);
                    let (asc_sub, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(32, scale) + asc_sub,
                        mid_x + mid_w,
                        &sub_el,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        if d.disabled { pal.text_disabled } else { pal.text_muted },
                    );

                    // Line 3: Mute button + Live Draggable Volume Slider + % Readout
                    let ctrl_y = cr.y + s(51, scale);
                    let ctrl_h = s(22, scale);
                    let mute_w = s(24, scale);
                    let muted_lbl = tr_sound("Muted");
                    let pct_w = s(40, scale).max(text.measure_width(&muted_lbl, 10.5, scale, FontRole::UiBold) + s(4, scale));
                    let mute_r = HitRect::new(mid_x, ctrl_y, mute_w, ctrl_h);
                    let sl_x = mid_x + mute_w + s(6, scale);
                    let sl_w = (mid_w - mute_w - s(6, scale) - pct_w - s(6, scale)).max(40);
                    let sl_r = HitRect::new(sl_x, ctrl_y, sl_w, ctrl_h);

                    let live_vol = match &state.dragging_device_vol {
                        Some((dk, v)) if dk == &key => *v,
                        _ => d.volume(),
                    };
                    let can_vol = !d.disabled;

                    // Mute icon button
                    let mute_hov = can_vol && state.hover_hit == Some(MainHit::DeviceMute(dir, i));
                    let mute_bg = if !can_vol {
                        pal.surface_alt
                    } else if d.mute {
                        pal.danger_bg
                    } else if mute_hov {
                        pal.pill_hover
                    } else {
                        pal.surface_alt
                    };
                    let mute_bdr = if !can_vol {
                        pal.border
                    } else if d.mute {
                        pal.danger_border
                    } else if mute_hov {
                        pal.border_strong
                    } else {
                        pal.border
                    };
                    let mute_rx = pal.radius(6, mute_r.w, mute_r.h, scale);
                    fill_box(surf, mute_r.x, mute_r.y, mute_r.w, mute_r.h, mute_rx, mute_bg);
                    stroke_box(surf, mute_r.x, mute_r.y, mute_r.w, mute_r.h, mute_rx, px1, mute_bdr);
                    let gsz = s(15, scale) as u32;
                    let spk = icons.speaker_glyph(
                        gsz,
                        if !can_vol {
                            pal.text_disabled
                        } else if d.mute {
                            pal.danger
                        } else {
                            pal.text
                        },
                        d.mute,
                    );
                    surf.blit_icon(
                        mute_r.x + (mute_r.w - gsz as i32) / 2,
                        mute_r.y + (mute_r.h - gsz as i32) / 2,
                        spk,
                    );
                    if can_vol {
                        layout.hits.push((mute_r, MainHit::DeviceMute(dir, i)));
                    }

                    // Inline volume slider
                    let sl_hov = can_vol
                        && (state.hover_hit == Some(MainHit::DeviceSlider(dir, i))
                            || state.dragging_device_vol.as_ref().is_some_and(|(dk, _)| dk == &key));
                    draw_modern_slider(
                        surf,
                        sl_r,
                        live_vol.clamp(0, 100),
                        pal,
                        scale,
                        can_vol,
                        d.mute,
                        sl_hov,
                        true,
                    );
                    if can_vol {
                        layout.device_slider_rects.push((key.clone(), sl_r));
                        layout.hits.push((sl_r, MainHit::DeviceSlider(dir, i)));
                    }

                    // Percentage readout
                    let pct_txt = if d.disabled {
                        "\u{2014}".to_string()
                    } else if d.mute {
                        muted_lbl.into_owned()
                    } else {
                        format!("{live_vol}%")
                    };
                    let pct_col = if d.disabled {
                        pal.text_disabled
                    } else if d.mute {
                        pal.danger
                    } else {
                        pal.text
                    };
                    let ptw = text.measure_width(&pct_txt, 10.5, scale, FontRole::UiBold);
                    let pct_ty = text.optical_baseline_y(ctrl_y, ctrl_h, 10.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        mid_x + mid_w - ptw,
                        pct_ty,
                        mid_x + mid_w + s(2, scale),
                        &pct_txt,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        pct_col,
                    );

                    // Line 4: Crisp segmented LED peak VU meter bar right under slider
                    let vu_level = if d.disabled || d.mute {
                        0.0
                    } else {
                        state.levels.get(&key).copied().unwrap_or(0.0)
                    };
                    let vu_pad = s(6, scale);
                    draw_vu_bar(
                        surf,
                        sl_r.x + vu_pad,
                        cr.y + s(78, scale),
                        (sl_r.w - 2 * vu_pad).max(16),
                        s(6, scale).max(4),
                        vu_level,
                        pal,
                        scale,
                    );
                }
            }

            if need_sb {
                let sb_x = body_x + body_w - sb_w;
                if let Some(sb) = draw_scrollbar(
                    surf,
                    sb_x,
                    list_y,
                    sb_w,
                    list_h,
                    scroll,
                    total_h,
                    list_h,
                    pal,
                    scale,
                    state.hover_hit == Some(MainHit::DeviceScroll(dir))
                        || state.pressed_hit == Some(MainHit::DeviceScroll(dir)),
                ) {
                    layout.device_scroll_thumb = Some(sb);
                    layout.hits.push((
                        HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        MainHit::DeviceScroll(dir),
                    ));
                }
            }

            if dir == Direction::Playback && bt_card_h > 0 {
                let bt_y = list_y + list_h + bt_gap;
                let bt_r = HitRect::new(body_x, bt_y, body_w, bt_card_h);
                let bt_hov = state.hover_hit == Some(MainHit::ToggleBtStereoLock);
                draw_surface_card(
                    surf,
                    bt_r,
                    if bt_hov { pal.card_hover } else { pal.card },
                    if bt_hov { pal.accent } else { pal.border },
                    px1,
                    pal,
                    scale,
                );
                let cb_y = bt_y + (bt_card_h - s(22, scale)) / 2;
                let _ = draw_checkbox(
                    surf,
                    text,
                    body_x + s(12, scale),
                    cb_y,
                    &tr_sound("Lock Bluetooth headphones to High-Quality Stereo (don't drop to mono headset mic)"),
                    state.bt_stereo_lock,
                    true,
                    bt_hov,
                    pal,
                    scale,
                );
                layout.hits.push((bt_r, MainHit::ToggleBtStereoLock));
            }
        }

        MainTab::Mixer => {
            let streams = snap.map(|sn| sn.sink_inputs.as_slice()).unwrap_or(&[]);
            let idle = snap.map(Snapshot::idle_routes).unwrap_or_default();
            let cards = streams.len() + idle.len();
            let sub_h = s(24, scale);
            let sec_label = tr_tpl("Active Audio Streams ({0})", "Активні аудіопотоки ({0})")
                .replace("{0}", &streams.len().to_string());
            let (_, _, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
            let (asc_s, desc_s, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
            let hint = tr_sound("Per-app volume and mute; output choices are remembered");
            let hw = text.measure_width(&hint, 10.5, scale, FontRole::UiRegular);
            draw_section_header(
                surf,
                text,
                body_x,
                body_y + s(3, scale),
                (body_w - hw - s(12, scale)).max(body_w / 3),
                &sec_label,
                pal,
                scale,
            );
            surf.draw_text(
                text,
                body_x + body_w - hw,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w,
                &hint,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );

            let list_y = body_y + sub_h + s(10, scale);
            let list_h = (body_bottom - list_y).max(s(60, scale));
            let list_r = HitRect::new(body_x, list_y, body_w, list_h);
            layout.mixer_list_rect = Some(list_r);

            let card_h = s(84, scale);
            let card_gap = s(10, scale);
            let stride = card_h + card_gap;
            let total_h = if cards == 0 {
                0
            } else {
                (cards as i32) * stride - card_gap
            };
            let need_sb = total_h > list_h;
            let sb_w = if need_sb { s(12, scale) } else { 0 };
            let content_w = (body_w - sb_w - if need_sb { s(6, scale) } else { 0 }).max(100);
            let max_scroll = (total_h - list_h).max(0);
            layout.mixer_scroll_max = max_scroll;
            let scroll = state.scroll_mixer.clamp(0, max_scroll);

            if cards == 0 {
                let empty_h = s(148, scale).min(list_h);
                let ey = list_y + (list_h - empty_h) / 2;
                let er = HitRect::new(body_x, ey, content_w, empty_h);
                draw_surface_card(surf, er, pal.card, pal.border, px1, pal, scale);
                let isz = s(32, scale) as u32;
                let app_ic = icons.device("app", isz, "");
                surf.blit_icon(body_x + (content_w - isz as i32) / 2, ey + s(20, scale), app_ic);
                let heading = tr_sound("No applications are currently playing audio");
                let htw = text.measure_width(&heading, 12.5, scale, FontRole::UiBold);
                let (ah, _, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    body_x + ((content_w - htw) / 2).max(s(12, scale)),
                    ey + s(62, scale) + ah,
                    body_x + content_w - s(12, scale),
                    &heading,
                    12.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let sub = tr_sound("Start playback in a browser, media player, or game to adjust its per-app level or route it to any output device.");
                let lines = wrap_lines(text, &sub, (content_w - s(64, scale)).min(s(480, scale)), 11.0, scale, FontRole::UiRegular);
                let mut cy = ey + s(88, scale);
                for ln in &lines {
                    let tw = text.measure_width(ln, 11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        body_x + ((content_w - tw) / 2).max(s(12, scale)),
                        cy + asc,
                        body_x + content_w - s(12, scale),
                        ln,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );
                    cy += lh;
                }
            } else if let Some(sn) = snap {
                let tile_sz = s(40, scale);
                let icon_sz = s(24, scale) as u32;
                let out_rem_lbl = tr_sound("Output Device (remembered)");
                let out_lbl = tr_sound("Output Device");
                let right_w = s(196, scale).max(
                    text.measure_width(&out_rem_lbl, 9.5, scale, FontRole::UiBold)
                        .max(text.measure_width(&out_lbl, 9.5, scale, FontRole::UiBold))
                        + s(4, scale),
                );

                for (i, si) in streams.iter().enumerate() {
                    let cy = list_y + (i as i32) * stride - scroll;
                    if cy + card_h <= list_y || cy >= list_y + list_h {
                        continue;
                    }
                    if cy < list_y - s(2, scale) || cy + card_h > list_y + list_h + s(2, scale) {
                        let vis_y0 = cy.max(list_y);
                        let vis_y1 = (cy + card_h).min(list_y + list_h);
                        surf.fill_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, pal.card);
                        surf.stroke_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, px1, pal.border);
                        continue;
                    }
                    let cr = HitRect::new(body_x, cy, content_w, card_h);
                    let row_hov = matches!(
                        state.hover_hit,
                        Some(MainHit::StreamSlider(id) | MainHit::StreamMute(id) | MainHit::StreamOutputCombo(id))
                        if id == si.index
                    );
                    draw_surface_card(
                        surf,
                        cr,
                        if row_hov { pal.card_hover } else { pal.card },
                        if row_hov { pal.border_strong } else { pal.border },
                        px1,
                        pal,
                        scale,
                    );
                    // Active playing stream indicator
                    if !si.corked && !si.mute {
                        let bar_w = s(3, scale).max(2);
                        let bar_h = (cr.h - s(20, scale)).max(s(12, scale));
                        let bar_r = pal.radius(bar_w, bar_w, bar_h, scale);
                        fill_box(surf, cr.x + s(5, scale), cr.y + s(10, scale), bar_w, bar_h, bar_r, pal.accent);
                    }

                    let tile_x = cr.x + s(16, scale);
                    let tile_y = cr.y + (card_h - tile_sz) / 2;
                    let tile_r = pal.radius(pal.tok.r_tile, tile_sz, tile_sz, scale);
                    fill_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, pal.surface_alt);
                    stroke_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, px1, pal.border);
                    let ic = icons.device("app", icon_sz, "");
                    surf.blit_icon(
                        tile_x + (tile_sz - icon_sz as i32) / 2,
                        tile_y + (tile_sz - icon_sz as i32) / 2,
                        ic,
                    );

                    // Right output device routing dropdown
                    let right_x = cr.x + cr.w - s(14, scale) - right_w;
                    let (asc_lbl, _, _) = text.line_metrics(9.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        right_x,
                        cr.y + s(16, scale) + asc_lbl,
                        right_x + right_w,
                        if sn.routes.contains_key(&si.route_key) {
                            &out_rem_lbl
                        } else {
                            &out_lbl
                        },
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_muted,
                    );
                    let sink_lbl = si
                        .sink_index
                        .and_then(|idx| sn.sink_by_index(idx))
                        .map(|d| tr_sound(&d.title(&sn.cards)).into_owned())
                        .unwrap_or_else(|| tr_sound("Default Output").into_owned());
                    let combo_r = HitRect::new(right_x, cr.y + s(34, scale), right_w, s(28, scale));
                    draw_combobox(
                        surf,
                        text,
                        combo_r,
                        &sink_lbl,
                        pal,
                        scale,
                        !sn.playback.is_empty(),
                        state.hover_hit == Some(MainHit::StreamOutputCombo(si.index)),
                    );
                    layout.stream_combo_rects.push((si.index, combo_r));
                    layout.hits.push((combo_r, MainHit::StreamOutputCombo(si.index)));

                    // Middle: App name + media subtitle + volume slider
                    let mid_x = tile_x + tile_sz + s(12, scale);
                    let mid_w = (right_x - s(16, scale) - mid_x).max(80);
                    let title = si.display_title();
                    let paused_lbl = tr_sound("Paused");
                    let badge_res = if si.corked {
                        text.measure_width(&paused_lbl, 9.5, scale, FontRole::UiBold) + s(20, scale)
                    } else {
                        0
                    };
                    let title_el = elide_text(text, &title, (mid_w - badge_res).max(40), 12.5, scale, FontRole::UiBold);
                    let (asc_t, _, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(12, scale) + asc_t,
                        mid_x + mid_w,
                        &title_el,
                        12.5,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    if si.corked {
                        let tw_t = text.measure_width(&title_el, 12.5, scale, FontRole::UiBold);
                        draw_badge_pill(
                            surf,
                            text,
                            mid_x + tw_t + s(8, scale),
                            cr.y + s(11, scale),
                            &paused_lbl,
                            pal.surface_alt,
                            pal.border,
                            pal.text_muted,
                            pal,
                            scale,
                        );
                    }

                    let media_sub = if !si.media_name.is_empty() && si.media_name != title {
                        si.media_name.clone()
                    } else if !si.binary.is_empty() && si.binary != title {
                        si.binary.clone()
                    } else {
                        tr_tpl("Stream #{0}", "Потік #{0}").replace("{0}", &si.index.to_string())
                    };
                    let sub_el = elide_text(text, &media_sub, mid_w, 10.5, scale, FontRole::UiRegular);
                    let (asc_sub, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(32, scale) + asc_sub,
                        mid_x + mid_w,
                        &sub_el,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );

                    // Stream Mute + Volume Slider + %
                    let ctrl_y = cr.y + s(52, scale);
                    let ctrl_h = s(22, scale);
                    let mute_w = s(24, scale);
                    let muted_lbl = tr_sound("Muted");
                    let pct_w = s(40, scale).max(text.measure_width(&muted_lbl, 10.5, scale, FontRole::UiBold) + s(4, scale));
                    let mute_r = HitRect::new(mid_x, ctrl_y, mute_w, ctrl_h);
                    let sl_x = mid_x + mute_w + s(6, scale);
                    let sl_w = (mid_w - mute_w - s(6, scale) - pct_w - s(6, scale)).max(40);
                    let sl_r = HitRect::new(sl_x, ctrl_y, sl_w, ctrl_h);

                    let live_vol = match state.dragging_stream_vol {
                        Some((idx, v)) if idx == si.index => v,
                        _ => si.volume(),
                    };

                    let mute_hov = state.hover_hit == Some(MainHit::StreamMute(si.index));
                    let mute_rx = pal.radius(6, mute_r.w, mute_r.h, scale);
                    fill_box(
                        surf,
                        mute_r.x,
                        mute_r.y,
                        mute_r.w,
                        mute_r.h,
                        mute_rx,
                        if si.mute {
                            pal.danger_bg
                        } else if mute_hov {
                            pal.pill_hover
                        } else {
                            pal.surface_alt
                        },
                    );
                    stroke_box(
                        surf,
                        mute_r.x,
                        mute_r.y,
                        mute_r.w,
                        mute_r.h,
                        mute_rx,
                        px1,
                        if si.mute { pal.danger_border } else { pal.border },
                    );
                    let gsz = s(15, scale) as u32;
                    let spk = icons.speaker_glyph(
                        gsz,
                        if si.mute { pal.danger } else { pal.text },
                        si.mute,
                    );
                    surf.blit_icon(
                        mute_r.x + (mute_r.w - gsz as i32) / 2,
                        mute_r.y + (mute_r.h - gsz as i32) / 2,
                        spk,
                    );
                    layout.hits.push((mute_r, MainHit::StreamMute(si.index)));

                    let sl_hov = state.hover_hit == Some(MainHit::StreamSlider(si.index))
                        || state.dragging_stream_vol.is_some_and(|(idx, _)| idx == si.index);
                    draw_modern_slider(
                        surf,
                        sl_r,
                        live_vol.clamp(0, 100),
                        pal,
                        scale,
                        true,
                        si.mute,
                        sl_hov,
                        true,
                    );
                    layout.stream_slider_rects.push((si.index, sl_r));
                    layout.hits.push((sl_r, MainHit::StreamSlider(si.index)));

                    let pct_txt = if si.mute {
                        muted_lbl.into_owned()
                    } else {
                        format!("{live_vol}%")
                    };
                    let ptw = text.measure_width(&pct_txt, 10.5, scale, FontRole::UiBold);
                    let pct_ty = text.optical_baseline_y(ctrl_y, ctrl_h, 10.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        mid_x + mid_w - ptw,
                        pct_ty,
                        mid_x + mid_w + s(2, scale),
                        &pct_txt,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        if si.mute { pal.danger } else { pal.text },
                    );
                }

                // Remembered outputs of apps that play nothing right now
                for (i, (key, sink)) in idle.iter().enumerate() {
                    let cy = list_y + ((streams.len() + i) as i32) * stride - scroll;
                    if cy + card_h <= list_y || cy >= list_y + list_h {
                        continue;
                    }
                    if cy < list_y - s(2, scale) || cy + card_h > list_y + list_h + s(2, scale) {
                        let vis_y0 = cy.max(list_y);
                        let vis_y1 = (cy + card_h).min(list_y + list_h);
                        surf.fill_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, pal.card);
                        surf.stroke_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, px1, pal.border);
                        continue;
                    }
                    let cr = HitRect::new(body_x, cy, content_w, card_h);
                    let idle_hov = matches!(
                        state.hover_hit,
                        Some(MainHit::IdleRouteCombo(idx) | MainHit::IdleRouteForget(idx)) if idx == i
                    );
                    draw_surface_card(
                        surf,
                        cr,
                        if idle_hov { pal.card_hover } else { pal.card },
                        if idle_hov { pal.border_strong } else { pal.border },
                        px1,
                        pal,
                        scale,
                    );
                    let tile_x = body_x + s(16, scale);
                    let tile_y = cy + (card_h - tile_sz) / 2;
                    let tile_r = pal.radius(pal.tok.r_tile, tile_sz, tile_sz, scale);
                    fill_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, pal.surface_alt);
                    stroke_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, px1, pal.border);
                    let off = (tile_sz - icon_sz as i32) / 2;
                    let ic = icons.device("app", icon_sz, "");
                    surf.blit_icon(tile_x + off, tile_y + off, ic);

                    let right_x = body_x + content_w - s(14, scale) - right_w;
                    let (asc_lbl, _, _) = text.line_metrics(9.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        right_x,
                        cy + s(16, scale) + asc_lbl,
                        right_x + right_w,
                        &out_rem_lbl,
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_muted,
                    );
                    let connected = sn.sink_title(sink).map(|t| tr_sound(&t).into_owned());
                    let combo_r = HitRect::new(right_x, cy + s(34, scale), right_w, s(28, scale));
                    let not_conn_lbl = tr_sound("Not connected");
                    draw_combobox(
                        surf,
                        text,
                        combo_r,
                        connected.as_deref().unwrap_or(not_conn_lbl.as_ref()),
                        pal,
                        scale,
                        true,
                        state.hover_hit == Some(MainHit::IdleRouteCombo(i)),
                    );
                    layout.idle_combo_rects.push((i, combo_r));
                    layout.hits.push((combo_r, MainHit::IdleRouteCombo(i)));

                    let forget_lbl = tr_sound("Forget");
                    let forget_w = s(72, scale).max(text.measure_width(&forget_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale));
                    let forget_r = HitRect::new(
                        right_x - s(12, scale) - forget_w,
                        combo_r.y,
                        forget_w,
                        combo_r.h,
                    );
                    draw_pill_button(
                        surf,
                        text,
                        forget_r,
                        &forget_lbl,
                        pal,
                        scale,
                        PillStyle::Secondary,
                        true,
                        state.hover_hit == Some(MainHit::IdleRouteForget(i)),
                        state.pressed_hit == Some(MainHit::IdleRouteForget(i)),
                    );
                    layout.hits.push((forget_r, MainHit::IdleRouteForget(i)));

                    let mid_x = tile_x + tile_sz + s(12, scale);
                    let mid_w = (forget_r.x - s(12, scale) - mid_x).max(60);
                    let sub = if connected.is_some() {
                        tr_sound("Not playing; used when it plays again")
                    } else {
                        tr_sound("Plays on the default output until this device is back")
                    };
                    for (line, y, pt, role, col) in [
                        (key.as_str(), 22, 12.5, FontRole::UiBold, pal.text),
                        (sub.as_ref(), 44, 10.5, FontRole::UiRegular, pal.text_muted),
                    ] {
                        let el = elide_text(text, line, mid_w, pt, scale, role);
                        let (asc_l, _, _) = text.line_metrics(pt, scale, role);
                        surf.draw_text(text, mid_x, cy + s(y, scale) + asc_l, mid_x + mid_w, &el, pt, scale, role, col);
                    }
                }
            }

            if need_sb {
                let sb_x = body_x + body_w - sb_w;
                if let Some(sb) = draw_scrollbar(
                    surf,
                    sb_x,
                    list_y,
                    sb_w,
                    list_h,
                    scroll,
                    total_h,
                    list_h,
                    pal,
                    scale,
                    state.hover_hit == Some(MainHit::MixerScroll)
                        || state.pressed_hit == Some(MainHit::MixerScroll),
                ) {
                    layout.mixer_scroll_thumb = Some(sb);
                    layout.hits.push((
                        HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        MainHit::MixerScroll,
                    ));
                }
            }
        }

        MainTab::Profiles => {
            let cards_count = snap.map(|sn| sn.card_order.len()).unwrap_or(0);
            let sub_h = s(24, scale);
            let sec_label = tr_tpl(
                "Audio Hardware & Profiles ({0})",
                "Аудіоапаратура та профілі ({0})",
            )
            .replace("{0}", &cards_count.to_string());
            let (asc_s, desc_s, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
            let hint = tr_sound("Click any profile pill to switch immediately");
            let hw = text.measure_width(&hint, 10.5, scale, FontRole::UiRegular);
            draw_section_header(
                surf,
                text,
                body_x,
                body_y + s(3, scale),
                (body_w - hw - s(12, scale)).max(body_w / 3),
                &sec_label,
                pal,
                scale,
            );
            surf.draw_text(
                text,
                body_x + body_w - hw,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w,
                &hint,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );

            let list_y = body_y + sub_h + s(10, scale);
            let list_h = (body_bottom - list_y).max(s(60, scale));
            let list_r = HitRect::new(body_x, list_y, body_w, list_h);
            layout.profiles_list_rect = Some(list_r);

            if let Some(sn) = snap {
                let card_gap = s(12, scale);
                let pill_h = s(26, scale);
                let pill_gap_x = s(6, scale);
                let pill_gap_y = s(6, scale);
                let pad_x = s(14, scale);
                let hdr_h = s(48, scale);

                // Pre-calculate card heights for exact scrolling
                let calc_card_h = |card: &pa::Card, cw: i32, text: &mut TextEngine| -> i32 {
                    let inner_w = (cw - 2 * pad_x).max(80);
                    let mut rx = 0;
                    let mut rows = 1;
                    for p in &card.profiles {
                        let lbl = if p.name == card.active_profile {
                            format!("\u{2713} {}", p.description)
                        } else if !p.available {
                            tr_tpl("{0} (unavail.)", "{0} (недоступ.)").replace("{0}", &p.description)
                        } else {
                            p.description.clone()
                        };
                        let pw = (text.measure_width(&lbl, 11.0, scale, FontRole::UiBold) + s(20, scale))
                            .min(inner_w);
                        if rx > 0 && rx + pw > inner_w {
                            rows += 1;
                            rx = 0;
                        }
                        rx += pw + pill_gap_x;
                    }
                    hdr_h + s(10, scale) + rows * pill_h + (rows - 1) * pill_gap_y + s(14, scale)
                };

                let mut heights_pass1 = Vec::with_capacity(sn.card_order.len());
                let mut total_h_p1 = 0;
                for cname in &sn.card_order {
                    if let Some(c) = sn.cards.get(cname) {
                        let ch = calc_card_h(c, body_w, text);
                        heights_pass1.push(ch);
                        total_h_p1 += ch + card_gap;
                    }
                }
                if total_h_p1 > 0 {
                    total_h_p1 -= card_gap;
                }
                let need_sb = total_h_p1 > list_h;
                let sb_w = if need_sb { s(12, scale) } else { 0 };
                let content_w = (body_w - sb_w - if need_sb { s(6, scale) } else { 0 }).max(100);

                let mut card_heights = Vec::with_capacity(sn.card_order.len());
                let mut total_h = 0;
                for cname in &sn.card_order {
                    if let Some(c) = sn.cards.get(cname) {
                        let ch = if need_sb {
                            calc_card_h(c, content_w, text)
                        } else {
                            heights_pass1[card_heights.len()]
                        };
                        card_heights.push(ch);
                        total_h += ch + card_gap;
                    }
                }
                if total_h > 0 {
                    total_h -= card_gap;
                }

                let max_scroll = (total_h - list_h).max(0);
                layout.profiles_scroll_max = max_scroll;
                let scroll = state.scroll_profiles.clamp(0, max_scroll);

                if sn.card_order.is_empty() {
                    let empty_h = s(100, scale).min(list_h);
                    let ey = list_y + (list_h - empty_h) / 2;
                    let er = HitRect::new(body_x, ey, content_w, empty_h);
                    draw_surface_card(surf, er, pal.card, pal.border, px1, pal, scale);
                    let msg = tr_sound("No physical audio cards detected.");
                    let tw = text.measure_width(&msg, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        body_x + (content_w - tw) / 2,
                        ey + (empty_h + asc - desc) / 2,
                        body_x + content_w - s(12, scale),
                        &msg,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );
                } else {
                    let mut cy = list_y - scroll;
                    for (ci, cname) in sn.card_order.iter().enumerate() {
                        let Some(card) = sn.cards.get(cname) else {
                            continue;
                        };
                        let ch = card_heights.get(ci).copied().unwrap_or(s(100, scale));
                        let next_y = cy + ch + card_gap;
                        if cy + ch <= list_y || cy >= list_y + list_h {
                            cy = next_y;
                            continue;
                        }
                        if cy < list_y - s(2, scale) || cy + ch > list_y + list_h + s(2, scale) {
                            let vis_y0 = cy.max(list_y);
                            let vis_y1 = (cy + ch).min(list_y + list_h);
                            surf.fill_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, pal.card);
                            surf.stroke_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, px1, pal.border);
                            cy = next_y;
                            continue;
                        }

                        let cr = HitRect::new(body_x, cy, content_w, ch);
                        let active_on = card.active_profile != "off";
                        draw_surface_card(surf, cr, pal.card, pal.border, px1, pal, scale);
                        if active_on {
                            let bar_w = s(3, scale).max(2);
                            let bar_h = s(24, scale);
                            let bar_r = pal.radius(bar_w, bar_w, bar_h, scale);
                            fill_box(surf, body_x + s(5, scale), cy + s(14, scale), bar_w, bar_h, bar_r, pal.accent);
                        }

                        // Card header
                        let is_hdmi = card.ports.values().any(|p| {
                            let t = p.port_type.to_ascii_lowercase();
                            t == "hdmi" || t == "displayport"
                        });
                        let icon_name = if is_hdmi { "hdmi" } else { "speakers" };
                        let tile_sz = s(32, scale);
                        let tile_x = body_x + pad_x + s(2, scale);
                        let tile_y = cy + s(10, scale);
                        let tile_r = pal.radius(8, tile_sz, tile_sz, scale);
                        fill_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, pal.surface_alt);
                        let isz = s(20, scale) as u32;
                        let ic = icons.device(icon_name, isz, "");
                        surf.blit_icon(
                            tile_x + (tile_sz - isz as i32) / 2,
                            tile_y + (tile_sz - isz as i32) / 2,
                            ic,
                        );

                        let dm_lbl = tr_sound("Device Manager");
                        let dm_btn_w = if devmgr_available && card.sysfs_path.is_some() {
                            s(112, scale).max(text.measure_width(&dm_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale))
                        } else {
                            0
                        };
                        let tx = tile_x + tile_sz + s(10, scale);
                        let tw_max = (content_w - (tx - body_x) - pad_x - dm_btn_w - s(8, scale)).max(60);
                        let (asc_t, _, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
                        let desc_el = elide_text(text, &card.description, tw_max, 12.0, scale, FontRole::UiBold);
                        surf.draw_text(
                            text,
                            tx,
                            cy + s(10, scale) + asc_t,
                            tx + tw_max,
                            &desc_el,
                            12.0,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );

                        let mut meta_parts = Vec::new();
                        if let Some(ref v) = card.vendor_name {
                            if !v.is_empty() {
                                meta_parts.push(v.as_str());
                            }
                        }
                        if let Some(ref a) = card.alsa_card_name {
                            if !a.is_empty() && a != &card.description {
                                meta_parts.push(a.as_str());
                            }
                        }
                        let meta_line = if meta_parts.is_empty() {
                            card.name.clone()
                        } else {
                            meta_parts.join(" \u{00b7} ")
                        };
                        let meta_el = elide_text(text, &meta_line, tw_max, 10.0, scale, FontRole::UiRegular);
                        let (asc_m, _, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
                        surf.draw_text(
                            text,
                            tx,
                            cy + s(28, scale) + asc_m,
                            tx + tw_max,
                            &meta_el,
                            10.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_muted,
                        );

                        if dm_btn_w > 0 {
                            let dm_r = HitRect::new(
                                body_x + content_w - pad_x - dm_btn_w,
                                cy + s(12, scale),
                                dm_btn_w,
                                s(26, scale),
                            );
                            draw_pill_button(
                                surf,
                                text,
                                dm_r,
                                &dm_lbl,
                                pal,
                                scale,
                                PillStyle::Ghost,
                                true,
                                state.hover_hit == Some(MainHit::CardDevMgr(ci)),
                                state.pressed_hit == Some(MainHit::CardDevMgr(ci)),
                            );
                            layout.hits.push((dm_r, MainHit::CardDevMgr(ci)));
                        }

                        // Divider
                        surf.fill_rect(body_x + pad_x, cy + hdr_h, content_w - 2 * pad_x, px1, pal.line);

                        // Wrapped clickable profile pills
                        let inner_w = (content_w - 2 * pad_x).max(80);
                        let mut px_cur = body_x + pad_x;
                        let mut py_cur = cy + hdr_h + s(10, scale);
                        for (pi, prof) in card.profiles.iter().enumerate() {
                            let is_active = prof.name == card.active_profile;
                            let lbl = if is_active {
                                format!("\u{2713} {}", prof.description)
                            } else if !prof.available {
                                tr_tpl("{0} (unavail.)", "{0} (недоступ.)")
                                    .replace("{0}", &prof.description)
                            } else {
                                prof.description.clone()
                            };
                            let pw = (text.measure_width(&lbl, 11.0, scale, FontRole::UiBold) + s(20, scale))
                                .min(inner_w);
                            if px_cur > body_x + pad_x && px_cur + pw > body_x + pad_x + inner_w {
                                px_cur = body_x + pad_x;
                                py_cur += pill_h + pill_gap_y;
                            }
                            let pr = HitRect::new(px_cur, py_cur, pw, pill_h);
                            let style = if is_active {
                                if prof.name == "off" {
                                    PillStyle::Danger
                                } else {
                                    PillStyle::Emerald
                                }
                            } else {
                                PillStyle::Secondary
                            };
                            draw_pill_button(
                                surf,
                                text,
                                pr,
                                &lbl,
                                pal,
                                scale,
                                style,
                                prof.available,
                                state.hover_hit == Some(MainHit::CardProfilePill(ci, pi)),
                                state.pressed_hit == Some(MainHit::CardProfilePill(ci, pi)),
                            );
                            if prof.available && !is_active {
                                layout.hits.push((pr, MainHit::CardProfilePill(ci, pi)));
                            }
                            px_cur += pw + pill_gap_x;
                        }

                        cy = next_y;
                    }
                }

                if need_sb {
                    let sb_x = body_x + body_w - sb_w;
                    if let Some(sb) = draw_scrollbar(
                        surf,
                        sb_x,
                        list_y,
                        sb_w,
                        list_h,
                        scroll,
                        total_h,
                        list_h,
                        pal,
                        scale,
                        state.hover_hit == Some(MainHit::ProfilesScroll)
                            || state.pressed_hit == Some(MainHit::ProfilesScroll),
                    ) {
                        layout.profiles_scroll_thumb = Some(sb);
                        layout.hits.push((
                            HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                            MainHit::ProfilesScroll,
                        ));
                    }
                }
            }
        }

        MainTab::Sounds => {
            // Card 1: Event Sound Scheme controls
            let top_card_h = s(86, scale);
            let top_r = HitRect::new(body_x, body_y, body_w, top_card_h);
            draw_surface_card(surf, top_r, pal.card, pal.border, px1, pal, scale);

            let pad_c = s(14, scale);
            let cb_r = draw_checkbox(
                surf,
                text,
                top_r.x + pad_c,
                top_r.y + s(14, scale),
                &tr_sound("Enable desktop event sounds"),
                settings.enable_event_sounds,
                true,
                state.hover_hit == Some(MainHit::EnableEventSounds),
                pal,
                scale,
            );
            layout.hits.push((cb_r, MainHit::EnableEventSounds));

            // Right-aligned Sound Scheme selector
            let schemes = sounds::available_schemes();
            let cur_scheme_raw = schemes
                .iter()
                .find(|(id, _)| id == &scheme_model.scheme)
                .map(|(_, t)| t.as_str())
                .unwrap_or(&scheme_model.scheme);
            let cur_scheme_title = tr_sound(cur_scheme_raw);
            let combo_w = s(220, scale).min(body_w / 2);
            let combo_h = s(28, scale);
            let combo_r = HitRect::new(
                top_r.x + top_r.w - pad_c - combo_w,
                top_r.y + s(11, scale),
                combo_w,
                combo_h,
            );
            let slbl = tr_sound("Sound Scheme:");
            let slbl_w = text.measure_width(&slbl, 11.0, scale, FontRole::UiRegular);
            let slbl_ty = text.optical_baseline_y(combo_r.y, combo_h, 11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                combo_r.x - s(8, scale) - slbl_w,
                slbl_ty,
                combo_r.x - s(4, scale),
                &slbl,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
            draw_combobox(
                surf,
                text,
                combo_r,
                &cur_scheme_title,
                pal,
                scale,
                true,
                state.hover_hit == Some(MainHit::SchemeCombo),
            );
            layout.scheme_combo_rect = Some(combo_r);
            layout.hits.push((combo_r, MainHit::SchemeCombo));

            let note_txt = tr_sound(if !scheme_model.enabled {
                "Event sounds are turned off."
            } else if scheme_model.scheme == "none" {
                "All desktop event sounds are muted (No Sounds)."
            } else if scheme_model.scheme == "custom" {
                "Custom event sound overrides active."
            } else {
                "Select any program event below to preview or customize its sound."
            });
            let comm_lbl = tr_sound("Call Ducking...");
            let comm_w = s(134, scale).max(text.measure_width(&comm_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale));
            surf.draw_text(
                text,
                top_r.x + pad_c,
                top_r.y + s(54, scale) + asc,
                top_r.x + top_r.w - pad_c - comm_w - s(10, scale),
                &note_txt,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );

            // Subtle Communications link button on bottom-right of top card
            let comm_r = HitRect::new(
                top_r.x + top_r.w - pad_c - comm_w,
                top_r.y + s(50, scale),
                comm_w,
                s(24, scale),
            );
            draw_pill_button(
                surf,
                text,
                comm_r,
                &comm_lbl,
                pal,
                scale,
                PillStyle::Ghost,
                true,
                state.hover_hit == Some(MainHit::OpenCommunications),
                state.pressed_hit == Some(MainHit::OpenCommunications),
            );
            layout.hits.push((comm_r, MainHit::OpenCommunications));

            // Card 2: Program Events list + Action bar
            let ev_card_y = top_r.y + top_r.h + s(12, scale);
            let ev_card_h = (body_bottom - ev_card_y).max(s(140, scale));
            let ev_card_r = HitRect::new(body_x, ev_card_y, body_w, ev_card_h);
            draw_surface_card(surf, ev_card_r, pal.card, pal.border, px1, pal, scale);

            let pe_lbl = tr_sound("Program Events");
            draw_section_header(
                surf,
                text,
                ev_card_r.x + pad_c,
                ev_card_r.y + s(11, scale),
                ev_card_r.w - 2 * pad_c,
                &pe_lbl,
                pal,
                scale,
            );

            let bar_h = s(44, scale);
            let list_x = ev_card_r.x + pad_c;
            let list_y = ev_card_r.y + s(36, scale);
            let list_w = ev_card_r.w - 2 * pad_c;
            let list_h = (ev_card_r.h - s(36, scale) - bar_h - s(6, scale)).max(s(60, scale));
            let ev_list_r = HitRect::new(list_x, list_y, list_w, list_h);
            layout.events_list_rect = Some(ev_list_r);

            let ev_rad = pal.radius(8, ev_list_r.w, ev_list_r.h, scale);
            fill_box(surf, ev_list_r.x, ev_list_r.y, ev_list_r.w, ev_list_r.h, ev_rad, pal.surface_alt);
            stroke_box(surf, ev_list_r.x, ev_list_r.y, ev_list_r.w, ev_list_r.h, ev_rad, px1, pal.border);

            let inner_x = ev_list_r.x + px1;
            let inner_y = ev_list_r.y + px1;
            let inner_w = (ev_list_r.w - 2 * px1).max(1);
            let inner_h = (ev_list_r.h - 2 * px1).max(1);
            let row_h = s(26, scale);
            let total_h = (scheme_model.events.len() as i32) * row_h;
            let need_sb = total_h > inner_h;
            let sb_w = if need_sb { s(12, scale) } else { 0 };
            let content_w = (inner_w - sb_w).max(1);
            let max_scroll = (total_h - inner_h).max(0);
            layout.events_scroll_max = max_scroll;
            let scroll = state.scroll_events.clamp(0, max_scroll);

            for (i, ev) in scheme_model.events.iter().enumerate() {
                let ry = inner_y + (i as i32) * row_h - scroll;
                if ry + row_h <= inner_y || ry >= inner_y + inner_h {
                    continue;
                }
                let vis_y0 = ry.max(inner_y);
                let vis_y1 = (ry + row_h).min(inner_y + inner_h);
                let rr = HitRect::new(inner_x, vis_y0, content_w, vis_y1 - vis_y0);
                layout.hits.push((rr, MainHit::EventRow(i)));
                if state.selected_event == Some(i) {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.accent_soft);
                } else if state.hover_hit == Some(MainHit::EventRow(i)) {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.card_hover);
                }
                let ty = text.optical_baseline_y(ry, row_h, 11.5, scale, FontRole::UiRegular);
                if ty >= inner_y + s(6, scale) && ty <= inner_y + inner_h - s(2, scale) {
                    let fname = match &ev.path {
                        Some(p) => std::path::Path::new(p)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.clone()),
                        None => tr_sound("(None)").into_owned(),
                    };
                    let fn_w = text.measure_width(&fname, 10.5, scale, FontRole::UiRegular).min(content_w / 2);
                    let ev_lbl_tr = tr_sound(&ev.label);
                    let el_lbl = elide_text(
                        text,
                        &ev_lbl_tr,
                        (content_w - fn_w - s(28, scale)).max(40),
                        11.5,
                        scale,
                        FontRole::UiRegular,
                    );
                    surf.draw_text(
                        text,
                        inner_x + s(10, scale),
                        ty,
                        inner_x + content_w - fn_w - s(14, scale),
                        &el_lbl,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    let el_fn = elide_text(text, &fname, fn_w + s(4, scale), 10.5, scale, FontRole::UiRegular);
                    let actual_fnw = text.measure_width(&el_fn, 10.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        inner_x + content_w - s(10, scale) - actual_fnw,
                        ty,
                        inner_x + content_w - s(6, scale),
                        &el_fn,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        if ev.path.is_some() { pal.text_muted } else { pal.text_disabled },
                    );
                }
            }
            if need_sb {
                let sb_x = inner_x + content_w;
                if let Some(sb) = draw_scrollbar(
                    surf,
                    sb_x,
                    inner_y,
                    sb_w,
                    inner_h,
                    scroll,
                    total_h,
                    inner_h,
                    pal,
                    scale,
                    state.hover_hit == Some(MainHit::EventScroll)
                        || state.pressed_hit == Some(MainHit::EventScroll),
                ) {
                    layout.events_scroll_thumb = Some(sb);
                    layout.hits.push((
                        HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        MainHit::EventScroll,
                    ));
                }
            }

            // Bottom action strip inside Program Events card
            let sel_ev = state.selected_event.and_then(|idx| scheme_model.events.get(idx));
            let has_path = sel_ev.and_then(|e| e.path.as_ref()).is_some();
            let has_ev = sel_ev.is_some();
            let act_y = ev_card_r.y + ev_card_r.h - s(36, scale);
            let act_h = s(26, scale);
            let test_ev_lbl = tr_sound("Test");
            let none_ev_lbl = tr_sound("(None)");
            let browse_ev_lbl = tr_sound("Browse...");
            let b_w = s(84, scale).max(
                [&test_ev_lbl, &none_ev_lbl, &browse_ev_lbl]
                    .iter()
                    .map(|l| text.measure_width(l, 11.0, scale, FontRole::UiBold) + s(18, scale))
                    .max()
                    .unwrap_or(0),
            );
            let browse_r = HitRect::new(ev_card_r.x + ev_card_r.w - pad_c - b_w, act_y, b_w, act_h);
            let none_r = HitRect::new(browse_r.x - s(8, scale) - b_w, act_y, b_w, act_h);
            let test_r = HitRect::new(none_r.x - s(8, scale) - b_w, act_y, b_w, act_h);

            let file_txt = match sel_ev {
                None => tr_sound("Select an event above").into_owned(),
                Some(ev) => match &ev.path {
                    Some(p) => std::path::Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.clone()),
                    None => tr_sound("(None)").into_owned(),
                },
            };
            let field_r = HitRect::new(list_x, act_y, (test_r.x - s(10, scale) - list_x).max(60), act_h);
            draw_line_edit(surf, text, field_r, &file_txt, pal, scale, true, has_ev, false, false);

            draw_pill_button(
                surf,
                text,
                test_r,
                &test_ev_lbl,
                pal,
                scale,
                PillStyle::Primary,
                has_path,
                state.hover_hit == Some(MainHit::TestEvent),
                state.pressed_hit == Some(MainHit::TestEvent),
            );
            draw_pill_button(
                surf,
                text,
                none_r,
                &none_ev_lbl,
                pal,
                scale,
                PillStyle::Secondary,
                has_ev && has_path,
                state.hover_hit == Some(MainHit::NoneEvent),
                state.pressed_hit == Some(MainHit::NoneEvent),
            );
            draw_pill_button(
                surf,
                text,
                browse_r,
                &browse_ev_lbl,
                pal,
                scale,
                PillStyle::Secondary,
                has_ev,
                state.hover_hit == Some(MainHit::BrowseEvent),
                state.pressed_hit == Some(MainHit::BrowseEvent),
            );
            layout.hits.push((test_r, MainHit::TestEvent));
            layout.hits.push((none_r, MainHit::NoneEvent));
            layout.hits.push((browse_r, MainHit::BrowseEvent));
        }

        MainTab::Communications => {
            let card_h = s(310, scale).min(body_h);
            let cr = HitRect::new(body_x, body_y, body_w, card_h);
            draw_surface_card(surf, cr, pal.card, pal.border, px1, pal, scale);

            let pad_c = s(18, scale);
            let ix = cr.x + pad_c;
            let mut cy = cr.y + pad_c;
            let iw = cr.w - 2 * pad_c;

            let isz = s(32, scale) as u32;
            let phone_ic = icons.device("phone", isz, "");
            surf.blit_icon(ix, cy, phone_ic);
            let tx = ix + isz as i32 + s(12, scale);
            let back_lbl = tr_sound("\u{2190} Back to Sounds");
            let back_w = s(122, scale).max(text.measure_width(&back_lbl, 11.0, scale, FontRole::UiRegular) + s(20, scale));
            let back_r = HitRect::new(cr.x + cr.w - pad_c - back_w, cy, back_w, s(26, scale));
            draw_pill_button(
                surf,
                text,
                back_r,
                &back_lbl,
                pal,
                scale,
                PillStyle::Secondary,
                true,
                state.hover_hit == Some(MainHit::BackToSounds),
                state.pressed_hit == Some(MainHit::BackToSounds),
            );
            layout.hits.push((back_r, MainHit::BackToSounds));

            let tw = (back_r.x - s(12, scale) - tx).max(60);
            let comm_intro = tr_sound("Communications & Call Ducking: control how other audio behaves while you make or take voice calls.");
            let after_intro = draw_wrapped(
                surf,
                text,
                tx,
                cy,
                tw,
                &comm_intro,
                11.5,
                scale,
                pal.text,
            );
            cy = after_intro.max(cy + isz as i32) + s(14, scale);

            let opts = [
                tr_sound("Mute all other sounds"),
                tr_sound("Reduce the volume of other sounds by 80%"),
                tr_sound("Reduce the volume of other sounds by 50%"),
                tr_sound("Do nothing"),
            ];
            for (i, lbl) in opts.iter().enumerate() {
                let rr = draw_radio(surf, text, ix, cy, lbl, i == 3, i == 3, pal, scale);
                layout.hits.push((rr, MainHit::CommRadio(i)));
                cy += rr.h + s(6, scale);
            }
            cy += s(10, scale);
            let comm_note = tr_sound("Only \u{201c}Do nothing\u{201d} is active on this sound server: PipeWire has no automatic role-ducking module enabled and exposes one default device per direction.");
            draw_wrapped(
                surf,
                text,
                ix,
                cy,
                iw,
                &comm_note,
                11.0,
                scale,
                pal.text_muted,
            );
        }
    }

    // -----------------------------------------------------------------------
    // 3. Neatly Grouped Bottom Action Bar (Set Default / Properties / Configure / Status / Refresh / Close)
    // -----------------------------------------------------------------------
    let fy = h - footer_h;
    surf.fill_rect(0, fy, w, footer_h, pal.header);
    surf.fill_rect(0, fy, w, px1, pal.border);

    let fbtn_h = s(28, scale);
    let fbtn_y = fy + (footer_h - fbtn_h) / 2;
    let close_lbl = tr_sound("Close");
    let ref_lbl = tr_sound("Refresh");
    let close_w = s(74, scale).max(text.measure_width(&close_lbl, 11.0, scale, FontRole::UiBold) + s(20, scale));
    let ref_w = s(76, scale).max(text.measure_width(&ref_lbl, 11.0, scale, FontRole::UiRegular) + s(20, scale));
    let close_r = HitRect::new(w - s(16, scale) - close_w, fbtn_y, close_w, fbtn_h);
    let ref_r = HitRect::new(close_r.x - s(8, scale) - ref_w, fbtn_y, ref_w, fbtn_h);

    draw_pill_button(
        surf,
        text,
        ref_r,
        &ref_lbl,
        pal,
        scale,
        PillStyle::Secondary,
        true,
        state.hover_hit == Some(MainHit::RefreshBtn),
        state.pressed_hit == Some(MainHit::RefreshBtn),
    );
    draw_pill_button(
        surf,
        text,
        close_r,
        &close_lbl,
        pal,
        scale,
        PillStyle::Primary,
        true,
        state.hover_hit == Some(MainHit::CloseBtn),
        state.pressed_hit == Some(MainHit::CloseBtn),
    );
    layout.hits.push((ref_r, MainHit::RefreshBtn));
    layout.hits.push((close_r, MainHit::CloseBtn));

    // Left grouped device actions on Playback / Recording tabs
    let mut left_end_x = s(16, scale);
    if let Some(dir) = state.tab.direction() {
        let target = snap.and_then(|sn| effective_selected_device(state, sn, dir, settings)).map(|(_, d)| d);
        let can_default = target.is_some_and(|d| !d.default && !d.disabled && !d.unplugged());
        let has_target = target.is_some();

        let grp_pad = s(3, scale);
        let grp_gap = s(4, scale);
        let f_sd_lbl = tr_sound("Set Default");
        let f_pr_lbl = tr_sound("Properties");
        let f_cfg_lbl = tr_sound("Configure");
        let sd_w = s(86, scale).max(text.measure_width(&f_sd_lbl, 11.0, scale, FontRole::UiBold) + s(18, scale));
        let pr_w = s(78, scale).max(text.measure_width(&f_pr_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale));
        let cfg_w = s(78, scale).max(text.measure_width(&f_cfg_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale));
        let grp_w = grp_pad * 2 + sd_w + pr_w + cfg_w + grp_gap * 2;
        let grp_h = fbtn_h + grp_pad * 2;
        let grp_x = s(16, scale);
        let grp_y = fy + (footer_h - grp_h) / 2;
        let grp_r = HitRect::new(grp_x, grp_y, grp_w, grp_h);
        let grp_rad = pal.radius(10, grp_r.w, grp_r.h, scale);
        fill_box(surf, grp_r.x, grp_r.y, grp_r.w, grp_r.h, grp_rad, pal.surface_alt);
        stroke_box(surf, grp_r.x, grp_r.y, grp_r.w, grp_r.h, grp_rad, px1, pal.border);

        let f_sd_r = HitRect::new(grp_x + grp_pad, fbtn_y, sd_w, fbtn_h);
        let f_pr_r = HitRect::new(f_sd_r.x + sd_w + grp_gap, fbtn_y, pr_w, fbtn_h);
        let f_cfg_r = HitRect::new(f_pr_r.x + pr_w + grp_gap, fbtn_y, cfg_w, fbtn_h);

        draw_pill_button(
            surf,
            text,
            f_sd_r,
            &f_sd_lbl,
            pal,
            scale,
            PillStyle::Primary,
            can_default,
            state.hover_hit == Some(MainHit::FooterSetDefault),
            state.pressed_hit == Some(MainHit::FooterSetDefault),
        );
        draw_pill_button(
            surf,
            text,
            f_pr_r,
            &f_pr_lbl,
            pal,
            scale,
            PillStyle::Secondary,
            has_target,
            state.hover_hit == Some(MainHit::FooterProperties),
            state.pressed_hit == Some(MainHit::FooterProperties),
        );
        draw_pill_button(
            surf,
            text,
            f_cfg_r,
            &f_cfg_lbl,
            pal,
            scale,
            PillStyle::Secondary,
            has_target,
            state.hover_hit == Some(MainHit::FooterConfigure),
            state.pressed_hit == Some(MainHit::FooterConfigure),
        );

        if can_default {
            layout.hits.push((f_sd_r, MainHit::FooterSetDefault));
        }
        if has_target {
            layout.hits.push((f_pr_r, MainHit::FooterProperties));
            layout.hits.push((f_cfg_r, MainHit::FooterConfigure));
            layout.footer_configure_rect = Some(f_cfg_r);
        }
        left_end_x = grp_x + grp_w + s(12, scale);
    }

    // Center / left live status dot + concise summary or message
    let dot_d = s(8, scale).max(6);
    let dot_r = dot_d as f32 * 0.5;
    let dot_cx = (left_end_x + dot_d / 2) as f32;
    let dot_cy = fy as f32 + footer_h as f32 * 0.5;
    let dot_col = if state.error.is_some() {
        pal.danger
    } else if snap.is_some() {
        pal.emerald
    } else {
        pal.amber
    };
    if pal.is_modern() {
        fill_circle_aa(surf, dot_cx, dot_cy, dot_r, dot_col);
    } else {
        surf.fill_rect(left_end_x, fy + (footer_h - dot_d) / 2, dot_d, dot_d, dot_col);
    }

    let status_txt = if !state.message.is_empty() {
        state.message.clone()
    } else if let Some(ref err) = state.error {
        err.clone()
    } else if let Some(sn) = snap {
        let srv_cow = if sn.server.is_empty() {
            tr_sound("Audio Server")
        } else if sn.server.contains("PipeWire") {
            Cow::Borrowed("PipeWire")
        } else {
            Cow::Borrowed(sn.server.as_str())
        };
        let outs = sn.playback.iter().filter(|d| !d.disabled).count();
        let ins = sn.recording.iter().filter(|d| !d.disabled).count();
        let apps = sn.sink_inputs.len();
        if state.tab.direction().is_some() {
            tr_tpl(
                "{0} \u{00b7} {1} out \u{00b7} {2} in",
                "{0} \u{00b7} {1} вих. \u{00b7} {2} вх.",
            )
            .replace("{0}", &srv_cow)
            .replace("{1}", &outs.to_string())
            .replace("{2}", &ins.to_string())
        } else if is_uk() {
            let ow = uk_plural(outs, "вивід", "виводи", "виводів");
            let iw = uk_plural(ins, "вхід", "входи", "входів");
            let aw = uk_plural(apps, "потік", "потоки", "потоків");
            format!("{srv_cow} \u{00b7} {outs} {ow} \u{00b7} {ins} {iw} \u{00b7} {apps} {aw}")
        } else {
            let out_s = if outs == 1 {
                tr_tpl("1 output", "1 вивід").to_string()
            } else {
                tr_tpl("{0} outputs", "{0} виводів").replace("{0}", &outs.to_string())
            };
            let in_s = if ins == 1 {
                tr_tpl("1 input", "1 вхід").to_string()
            } else {
                tr_tpl("{0} inputs", "{0} входів").replace("{0}", &ins.to_string())
            };
            let app_s = if apps == 1 {
                tr_tpl("1 stream", "1 потік").to_string()
            } else {
                tr_tpl("{0} streams", "{0} потоків").replace("{0}", &apps.to_string())
            };
            format!("{srv_cow} \u{00b7} {out_s} \u{00b7} {in_s} \u{00b7} {app_s}")
        }
    } else {
        tr_sound("Connecting...").into_owned()
    };
    let st_x = left_end_x + dot_d + s(7, scale);
    let st_max_w = (ref_r.x - s(10, scale) - st_x).max(24);
    if st_max_w > s(36, scale) {
        let st_el = elide_text(text, &status_txt, st_max_w, 10.5, scale, FontRole::UiRegular);
        let st_ty = text.optical_baseline_y(fy, footer_h, 10.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            st_x,
            st_ty,
            ref_r.x - s(8, scale),
            &st_el,
            10.5,
            scale,
            FontRole::UiRegular,
            if !state.message.is_empty() || state.error.is_some() {
                pal.amber
            } else {
                pal.text_muted
            },
        );
    }

    // -----------------------------------------------------------------------
    // 4. Optional F1 Help / About Modal
    // -----------------------------------------------------------------------
    if state.show_about {
        surf.dim_all(120);
        let shortcuts = [
            (tr_sound("1 \u{2013} 5 / Ctrl+Tab"), tr_sound("Switch Audio Center tabs")),
            (tr_sound("Up / Down"), tr_sound("Select device or sound event")),
            (tr_sound("Enter / Double-Click"), tr_sound("Open Device Properties")),
            (tr_sound("Right-Click"), tr_sound("Test, Disable/Enable, Default, Theme")),
            (Cow::Borrowed("F5"), tr_sound("Refresh devices & streams")),
            (tr_sound("F1 / Esc"), tr_sound("Toggle Help / Close window")),
        ];
        let about_title = tr_sound("Audio Center — NFUA OS");
        let about_sub = tr_sound("Native PipeWire / PulseAudio Audio Center");
        let max_k_w = shortcuts
            .iter()
            .map(|(k, _)| text.measure_width(k, 11.0, scale, FontRole::UiBold))
            .max()
            .unwrap_or(0);
        let key_col_w = s(146, scale).max(max_k_w + s(14, scale));
        let max_d_w = shortcuts
            .iter()
            .map(|(_, d)| text.measure_width(d, 11.0, scale, FontRole::UiRegular))
            .max()
            .unwrap_or(0);
        let max_hdr_w = text
            .measure_width(&about_title, 13.5, scale, FontRole::UiBold)
            .max(text.measure_width(&about_sub, 11.0, scale, FontRole::UiRegular))
            + s(84, scale);
        let need_mw = s(380, scale)
            .max(s(36, scale) + key_col_w + max_d_w + s(12, scale))
            .max(max_hdr_w);
        let mw = need_mw.min(w - s(28, scale));
        let mh = s(292, scale).min(h - s(28, scale));
        let mx = (w - mw) / 2;
        let my = (h - mh) / 2;
        let mr = HitRect::new(mx, my, mw, mh);
        draw_surface_card(surf, mr, pal.card, pal.border_strong, px1, pal, scale);

        let alogo = s(36, scale);
        surf.draw_nfua_logo_3x3(mx + s(18, scale), my + s(18, scale), alogo);
        let (asc_h, _, _) = text.line_metrics(13.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            mx + s(66, scale),
            my + s(20, scale) + asc_h,
            mx + mw - s(16, scale),
            &about_title,
            13.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        surf.draw_text(
            text,
            mx + s(66, scale),
            my + s(40, scale) + asc,
            mx + mw - s(16, scale),
            &about_sub,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_muted,
        );
        let mut cy = my + s(68, scale);
        surf.fill_rect(mx + s(18, scale), cy, mw - s(36, scale), px1, pal.line);
        cy += s(12, scale);
        for (k, dsc) in &shortcuts {
            surf.draw_text(
                text,
                mx + s(18, scale),
                cy + asc,
                mx + s(18, scale) + key_col_w,
                k,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            surf.draw_text(
                text,
                mx + s(18, scale) + key_col_w + s(6, scale),
                cy + asc,
                mx + mw - s(16, scale),
                dsc,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
            cy += s(22, scale);
        }
        let ok_lbl = tr_sound("OK");
        let aok_w = s(84, scale).max(text.measure_width(&ok_lbl, 11.0, scale, FontRole::UiBold) + s(22, scale));
        let aok_h = s(28, scale);
        let aok = HitRect::new(mx + mw - s(18, scale) - aok_w, my + mh - s(16, scale) - aok_h, aok_w, aok_h);
        draw_pill_button(
            surf,
            text,
            aok,
            &ok_lbl,
            pal,
            scale,
            PillStyle::Primary,
            true,
            state.hover_hit == Some(MainHit::AboutOk),
            state.pressed_hit == Some(MainHit::AboutOk),
        );
        layout.hits.clear();
        layout.hits.push((aok, MainHit::AboutOk));
    }

    layout
}

// ---------------------------------------------------------------------------
// Modernized Properties Sub-Dialog Renderer
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn render_props_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SoundIconCache,
    ps: &PropsState,
    dev: Option<&pa::Device>,
    snap: Option<&Snapshot>,
    devmgr_available: bool,
    pal: &Palette,
    scale: f32,
) -> PropsLayout {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let px1 = s(1, scale).max(1);
    let mut layout = PropsLayout::default();

    surf.clear(pal.canvas);

    // Top Header with segmented pill tabs
    let header_h = s(52, scale);
    surf.fill_rect(0, 0, w, header_h, pal.header);
    surf.fill_rect(0, header_h - px1, w, px1, pal.border);

    let vis_tabs = ps.visible_tabs(dev);
    let tabs_spec: Vec<(PropsTab, Cow<'static, str>, i32)> =
        vis_tabs.iter().map(|&t| (t, tr_sound(t.title()), 88)).collect();
    let active_tab = if vis_tabs.contains(&ps.tab) {
        ps.tab
    } else {
        PropsTab::General
    };
    let hov_tab = match ps.hover_hit {
        Some(PropsHit::Tab(t)) => Some(t),
        _ => None,
    };
    let tray_h = s(34, scale);
    let tray_y = (header_h - tray_h) / 2;
    let (_, tab_rects) = draw_segmented_pills(
        surf,
        text,
        &tabs_spec,
        active_tab,
        hov_tab,
        s(16, scale),
        tray_y,
        tray_h,
        pal,
        scale,
    );
    for (r, tid) in tab_rects {
        layout.hits.push((r, PropsHit::Tab(tid)));
    }

    // Bottom footer bar
    let footer_h = s(48, scale);
    let fy = h - footer_h;
    surf.fill_rect(0, fy, w, footer_h, pal.header);
    surf.fill_rect(0, fy, w, px1, pal.border);

    let btn_h = s(28, scale);
    let ok_lbl = tr_sound("OK");
    let cancel_lbl = tr_sound("Cancel");
    let apply_lbl = tr_sound("Apply");
    let ok_w = s(80, scale).max(text.measure_width(&ok_lbl, 11.0, scale, FontRole::UiBold) + s(20, scale));
    let cancel_w = s(80, scale).max(text.measure_width(&cancel_lbl, 11.0, scale, FontRole::UiRegular) + s(20, scale));
    let apply_w = s(80, scale).max(text.measure_width(&apply_lbl, 11.0, scale, FontRole::UiRegular) + s(20, scale));
    let btn_gap = s(8, scale);
    let btn_y = fy + (footer_h - btn_h) / 2;
    let apply_r = HitRect::new(w - s(16, scale) - apply_w, btn_y, apply_w, btn_h);
    let cancel_r = HitRect::new(apply_r.x - btn_gap - cancel_w, btn_y, cancel_w, btn_h);
    let ok_r = HitRect::new(cancel_r.x - btn_gap - ok_w, btn_y, ok_w, btn_h);

    let ix = s(16, scale);
    let iy = header_h + s(16, scale);
    let iw = (w - s(32, scale)).max(120);
    let (asc, desc, lh_raw) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let lh = lh_raw.max(s(16, scale));
    let enabled = !ps.gone;
    let card = dev
        .and_then(|d| d.card_name.as_ref())
        .and_then(|cn| snap.and_then(|sn| sn.cards.get(cn)));

    match active_tab {
        PropsTab::General => {
            let mut cy = iy;
            // Device identity card
            let id_h = s(58, scale);
            draw_surface_card(surf, HitRect::new(ix, cy, iw, id_h), pal.card, pal.border, px1, pal, scale);
            let isz = s(32, scale) as u32;
            let icon_name = dev.map(pa::Device::icon).unwrap_or("speakers");
            let status = dev.map(pa::Device::status).unwrap_or("");
            let ic = icons.device(icon_name, isz, status);
            surf.blit_icon(ix + s(14, scale), cy + (id_h - isz as i32) / 2, ic);
            let name_r = HitRect::new(
                ix + s(58, scale),
                cy + (id_h - s(28, scale)) / 2,
                iw - s(72, scale),
                s(28, scale),
            );
            let shown_title = tr_sound(&ps.title);
            draw_line_edit(surf, text, name_r, &shown_title, pal, scale, true, enabled, false, false);
            cy += id_h + s(12, scale);

            // Controller Information card
            let ctrl_name = dev
                .and_then(|d| snap.map(|sn| d.controller(&sn.cards)))
                .unwrap_or_default();
            let mut vendor_lines = Vec::new();
            if let Some(c) = card {
                if let Some(ref v) = c.vendor_name {
                    if !v.is_empty() {
                        vendor_lines.push(v.clone());
                    }
                }
                if let Some(ref a) = c.alsa_card_name {
                    if !a.is_empty() {
                        vendor_lines.push(format!("ALSA: {a}"));
                    }
                }
            }
            let c1_h = s(80, scale) + if vendor_lines.len() >= 2 { s(14, scale) } else { 0 };
            draw_surface_card(surf, HitRect::new(ix, cy, iw, c1_h), pal.card, pal.border, px1, pal, scale);
            let gx = ix + s(14, scale);
            let mut gy = cy + s(11, scale);
            let ctrl_hdr = tr_sound("Controller Information");
            draw_section_header(surf, text, gx, gy, iw - s(28, scale), &ctrl_hdr, pal, scale);
            gy += s(22, scale);

            let dm_lbl = tr_sound("Properties");
            let dm_w = s(86, scale).max(text.measure_width(&dm_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale));
            let dm_btn = HitRect::new(ix + iw - s(14, scale) - dm_w, gy, dm_w, s(26, scale));
            let dm_en = enabled && card.and_then(|c| c.sysfs_path.as_ref()).is_some() && devmgr_available;
            draw_pill_button(
                surf,
                text,
                dm_btn,
                &dm_lbl,
                pal,
                scale,
                PillStyle::Secondary,
                dm_en,
                state_eq(ps.hover_hit, PropsHit::DevMgrProps),
                state_eq(ps.pressed_hit, PropsHit::DevMgrProps),
            );
            layout.hits.push((dm_btn, PropsHit::DevMgrProps));
            let tw_max = (dm_btn.x - s(10, scale) - gx).max(40);
            let el_ctrl = elide_text(text, &ctrl_name, tw_max, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                gx,
                gy + asc,
                gx + tw_max,
                &el_ctrl,
                11.5,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.text_disabled },
            );
            let mut vy = gy + lh + s(2, scale);
            for vl in &vendor_lines {
                let el = elide_text(text, vl, tw_max, 10.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    gx,
                    vy + asc,
                    gx + tw_max,
                    &el,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                vy += lh;
            }
            cy += c1_h + s(12, scale);

            // Jack Information card
            let c2_h = s(98, scale);
            draw_surface_card(surf, HitRect::new(ix, cy, iw, c2_h), pal.card, pal.border, px1, pal, scale);
            let jack_hdr = tr_sound("Jack Information");
            draw_section_header(surf, text, gx, cy + s(10, scale), iw - s(28, scale), &jack_hdr, pal, scale);
            let j_r = HitRect::new(gx, cy + s(32, scale), iw - s(28, scale), s(54, scale));
            let j_rad = pal.radius(pal.tok.r_input, j_r.w, j_r.h, scale);
            fill_box(surf, j_r.x, j_r.y, j_r.w, j_r.h, j_rad, pal.surface_alt);
            stroke_box(surf, j_r.x, j_r.y, j_r.w, j_r.h, j_rad, px1, pal.border);
            let mut jy = j_r.y + s(6, scale);
            let ports = dev.map(|d| d.ports.as_slice()).unwrap_or(&[]);
            if ports.is_empty() {
                let no_jack = tr_sound("No jack information");
                surf.draw_text(
                    text,
                    j_r.x + s(8, scale),
                    jy + asc,
                    j_r.x + j_r.w - s(8, scale),
                    &no_jack,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
            } else {
                for p in ports.iter().take(3) {
                    let av_tr = tr_sound(pa::avail_label(&p.availability));
                    let mut line = format!("{} ({av_tr})", p.description);
                    if let Some(ref prod) = p.product_name {
                        if !prod.is_empty() {
                            line.push_str(": ");
                            line.push_str(prod);
                        }
                    }
                    let el = elide_text(text, &line, j_r.w - s(16, scale), 11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        j_r.x + s(8, scale),
                        jy + asc,
                        j_r.x + j_r.w - s(6, scale),
                        &el,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        if enabled { pal.text } else { pal.text_disabled },
                    );
                    jy += lh;
                }
            }
            cy += c2_h + s(12, scale);

            // Connector / Profile / Device usage dropdowns
            let conn_lbl = tr_sound("Connector:");
            let prof_lbl_t = tr_sound("Profile:");
            let usage_lbl_t = tr_sound("Device usage:");
            let max_lbl_w = [&conn_lbl, &prof_lbl_t, &usage_lbl_t]
                .iter()
                .map(|l| text.measure_width(l, 11.5, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let lbl_w = s(92, scale).max(max_lbl_w + s(12, scale));
            let combo_x = ix + lbl_w;
            let combo_w = (iw - lbl_w).max(80);
            let combo_h = s(28, scale);
            let row_gap = s(8, scale);

            let show_port = dev.is_some_and(|d| d.ports.len() > 1 && !d.disabled);
            if show_port {
                let d = dev.unwrap();
                surf.draw_text(
                    text,
                    ix,
                    cy + (combo_h + asc - desc) / 2,
                    combo_x - s(6, scale),
                    &conn_lbl,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                let plabel = d
                    .ports
                    .iter()
                    .find(|p| p.name == ps.selected_port)
                    .map(|p| {
                        if p.availability == "not available" {
                            format!("{} ({})", p.description, tr_sound("unplugged"))
                        } else {
                            p.description.clone()
                        }
                    })
                    .unwrap_or_else(|| ps.selected_port.clone());
                let cr = HitRect::new(combo_x, cy, combo_w, combo_h);
                draw_combobox(
                    surf,
                    text,
                    cr,
                    &plabel,
                    pal,
                    scale,
                    enabled,
                    state_eq(ps.hover_hit, PropsHit::PortCombo),
                );
                layout.port_combo_rect = Some(cr);
                layout.hits.push((cr, PropsHit::PortCombo));
                cy += combo_h + row_gap;
            }

            if let Some(c) = card {
                surf.draw_text(
                    text,
                    ix,
                    cy + (combo_h + asc - desc) / 2,
                    combo_x - s(6, scale),
                    &prof_lbl_t,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                let prof_lbl = c
                    .profile(&ps.selected_profile)
                    .map(|p| p.description.as_str())
                    .unwrap_or(&ps.selected_profile);
                let pr = HitRect::new(combo_x, cy, combo_w, combo_h);
                draw_combobox(
                    surf,
                    text,
                    pr,
                    prof_lbl,
                    pal,
                    scale,
                    enabled,
                    state_eq(ps.hover_hit, PropsHit::ProfileCombo),
                );
                layout.profile_combo_rect = Some(pr);
                layout.hits.push((pr, PropsHit::ProfileCombo));
                cy += combo_h + row_gap;

                surf.draw_text(
                    text,
                    ix,
                    cy + (combo_h + asc - desc) / 2,
                    combo_x - s(6, scale),
                    &usage_lbl_t,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                let usage_lbl = tr_sound(if ps.usage_enabled {
                    "Use this device (enable)"
                } else {
                    "Don't use this device (disable)"
                });
                let ur = HitRect::new(combo_x, cy, combo_w, combo_h);
                draw_combobox(
                    surf,
                    text,
                    ur,
                    &usage_lbl,
                    pal,
                    scale,
                    enabled,
                    state_eq(ps.hover_hit, PropsHit::UsageCombo),
                );
                layout.usage_combo_rect = Some(ur);
                layout.hits.push((ur, PropsHit::UsageCombo));
            }
        }

        PropsTab::Levels => {
            let mut cy = iy;
            let card_h = s(94, scale);
            draw_surface_card(surf, HitRect::new(ix, cy, iw, card_h), pal.card, pal.border, px1, pal, scale);

            let gx = ix + s(16, scale);
            let gw = iw - s(32, scale);
            let levels_hdr = tr_sound(&ps.title);
            draw_section_header(surf, text, gx, cy + s(12, scale), gw, &levels_hdr, pal, scale);

            let ctrl_y = cy + s(44, scale);
            let ctrl_h = s(28, scale);
            let bal_lbl = tr_sound("Balance...");
            let bal_w = s(90, scale).max(text.measure_width(&bal_lbl, 11.0, scale, FontRole::UiRegular) + s(18, scale));
            let mute_w = s(32, scale);
            let val_w = s(46, scale);
            let gap = s(8, scale);
            let bal_r = HitRect::new(gx + gw - bal_w, ctrl_y, bal_w, ctrl_h);
            let mute_r = HitRect::new(bal_r.x - gap - mute_w, ctrl_y, mute_w, ctrl_h);
            let val_r = HitRect::new(mute_r.x - gap - val_w, ctrl_y, val_w, ctrl_h);
            let sl_r = HitRect::new(gx, ctrl_y, (val_r.x - gap - gx).max(40), ctrl_h);

            draw_modern_slider(
                surf,
                sl_r,
                ps.slider_val,
                pal,
                scale,
                enabled,
                ps.muted,
                ps.dragging_master || state_eq(ps.hover_hit, PropsHit::MasterSlider),
                false,
            );
            layout.master_slider_rect = Some(sl_r);
            layout.hits.push((sl_r, PropsHit::MasterSlider));

            draw_line_edit(
                surf,
                text,
                val_r,
                &ps.vol_text,
                pal,
                scale,
                false,
                enabled,
                ps.vol_focused,
                true,
            );
            layout.hits.push((val_r, PropsHit::VolEdit));

            // Mute pill button
            let m_hov = state_eq(ps.hover_hit, PropsHit::MuteBtn) && enabled;
            let mute_rx = pal.radius(8, mute_r.w, mute_r.h, scale);
            fill_box(
                surf,
                mute_r.x,
                mute_r.y,
                mute_r.w,
                mute_r.h,
                mute_rx,
                if !enabled {
                    pal.surface_alt
                } else if ps.muted {
                    pal.danger_bg
                } else if m_hov {
                    pal.pill_hover
                } else {
                    pal.pill_bg
                },
            );
            stroke_box(
                surf,
                mute_r.x,
                mute_r.y,
                mute_r.w,
                mute_r.h,
                mute_rx,
                px1,
                if ps.muted && enabled { pal.danger_border } else { pal.border },
            );
            let glyph_sz = s(18, scale) as u32;
            let spk = icons.speaker_glyph(
                glyph_sz,
                if !enabled {
                    pal.text_disabled
                } else if ps.muted {
                    pal.danger
                } else {
                    pal.text
                },
                ps.muted,
            );
            surf.blit_icon(
                mute_r.x + (mute_r.w - glyph_sz as i32) / 2,
                mute_r.y + (mute_r.h - glyph_sz as i32) / 2,
                spk,
            );
            layout.hits.push((mute_r, PropsHit::MuteBtn));

            let has_multi = dev.is_some_and(|d| d.channels.len() > 1);
            draw_pill_button(
                surf,
                text,
                bal_r,
                &bal_lbl,
                pal,
                scale,
                PillStyle::Secondary,
                enabled && has_multi,
                state_eq(ps.hover_hit, PropsHit::BalanceBtn),
                state_eq(ps.pressed_hit, PropsHit::BalanceBtn),
            );
            layout.hits.push((bal_r, PropsHit::BalanceBtn));
            cy += card_h + s(12, scale);

            if ps.balance_open {
                if let Some(d) = dev {
                    let nch = d.channels.len();
                    let row_step = s(28, scale);
                    let gb_h = s(38, scale) + (nch as i32) * row_step + s(10, scale);
                    draw_surface_card(surf, HitRect::new(ix, cy, iw, gb_h), pal.card, pal.border, px1, pal, scale);
                    let ch_bal_hdr = tr_sound("Channel Balance");
                    draw_section_header(surf, text, gx, cy + s(12, scale), gw, &ch_bal_hdr, pal, scale);
                    let mut by = cy + s(36, scale);
                    let max_ch_w = d
                        .channels
                        .iter()
                        .map(|(cname, _)| {
                            let l = pa::channel_display_name(cname);
                            let lt = tr_sound(&l);
                            text.measure_width(&lt, 11.5, scale, FontRole::UiRegular)
                        })
                        .max()
                        .unwrap_or(s(14, scale));
                    let ch_lbl_w = (max_ch_w + s(10, scale)).max(s(22, scale));
                    let ch_val_w = s(32, scale);
                    for (ci, (cname, _)) in d.channels.iter().enumerate() {
                        let ch_raw = pa::channel_display_name(cname);
                        let ch_txt = tr_sound(&ch_raw);
                        let rv = ps.real_levels.get(ci).copied().unwrap_or(0);
                        surf.draw_text(
                            text,
                            gx,
                            by + (s(22, scale) + asc - desc) / 2,
                            gx + ch_lbl_w,
                            &ch_txt,
                            11.5,
                            scale,
                            FontRole::UiBold,
                            if enabled { pal.text } else { pal.text_disabled },
                        );
                        let csr = HitRect::new(
                            gx + ch_lbl_w,
                            by,
                            (gw - ch_lbl_w - ch_val_w - s(8, scale)).max(40),
                            s(22, scale),
                        );
                        draw_modern_slider(
                            surf,
                            csr,
                            rv.clamp(0, 100),
                            pal,
                            scale,
                            enabled,
                            ps.muted,
                            ps.dragging_chan == Some(ci)
                                || state_eq(ps.hover_hit, PropsHit::BalanceSlider(ci)),
                            true,
                        );
                        layout.chan_slider_rects.push((ci, csr));
                        layout.hits.push((csr, PropsHit::BalanceSlider(ci)));

                        let vstr = format!("{rv}%");
                        let vw = text.measure_width(&vstr, 11.0, scale, FontRole::UiRegular);
                        surf.draw_text(
                            text,
                            gx + gw - vw,
                            by + (s(22, scale) + asc - desc) / 2,
                            gx + gw + s(2, scale),
                            &vstr,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            if enabled { pal.text_muted } else { pal.text_disabled },
                        );
                        by += row_step;
                    }
                }
            }
        }

        PropsTab::Advanced => {
            let mut cy = iy;
            let gb_h = s(174, scale);
            draw_surface_card(surf, HitRect::new(ix, cy, iw, gb_h), pal.card, pal.border, px1, pal, scale);
            let gx = ix + s(16, scale);
            let gw = iw - s(32, scale);
            let mut gy = cy + s(14, scale);
            draw_section_header(surf, text, gx, gy, gw, &tr_sound("Default Format"), pal, scale);
            gy += s(24, scale);
            surf.draw_text(
                text,
                gx,
                gy + asc,
                gx + gw,
                &tr_sound("The sample rate and bit depth used by the sound server:"),
                11.5,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.text_disabled },
            );
            gy += lh + s(8, scale);
            let show_test = dev.is_some_and(|d| d.direction == Direction::Playback);
            let test_en = enabled && dev.is_some_and(|d| !d.unplugged());
            let fmt_str = dev
                .map(|d| tr_format_text(&d.spec))
                .unwrap_or_else(|| tr_sound("unknown").into_owned());
            let test_adv_lbl = tr_sound("Test");
            let test_adv_w = s(84, scale).max(text.measure_width(&test_adv_lbl, 11.0, scale, FontRole::UiBold) + s(18, scale));
            let fmt_w = if show_test { gw - test_adv_w - s(8, scale) } else { gw };
            let fmt_r = HitRect::new(gx, gy, fmt_w, s(28, scale));
            draw_combobox(surf, text, fmt_r, &fmt_str, pal, scale, false, false);
            if show_test {
                let tr = HitRect::new(gx + gw - test_adv_w, gy, test_adv_w, s(28, scale));
                draw_pill_button(
                    surf,
                    text,
                    tr,
                    &test_adv_lbl,
                    pal,
                    scale,
                    PillStyle::Primary,
                    test_en,
                    state_eq(ps.hover_hit, PropsHit::AdvTestBtn),
                    state_eq(ps.pressed_hit, PropsHit::AdvTestBtn),
                );
                layout.hits.push((tr, PropsHit::AdvTestBtn));
            }
            gy += s(36, scale);
            draw_wrapped(
                surf,
                text,
                gx,
                gy,
                gw,
                &tr_sound("PipeWire runs every device at the graph's active rate and chooses the format dynamically."),
                10.5,
                scale,
                if enabled { pal.text_muted } else { pal.text_disabled },
            );
            cy += gb_h + s(12, scale);

            let info_h = s(92, scale);
            draw_surface_card(surf, HitRect::new(ix, cy, iw, info_h), pal.card, pal.border, px1, pal, scale);
            let unk_tr = tr_sound("unknown");
            let dev_spec = dev
                .map(|d| if d.spec.is_empty() { unk_tr.as_ref() } else { d.spec.as_str() })
                .unwrap_or(unk_tr.as_ref());
            let srv_spec = snap
                .map(|sn| if sn.spec.is_empty() { unk_tr.as_ref() } else { sn.spec.as_str() })
                .unwrap_or(unk_tr.as_ref());
            let st_raw = dev
                .map(|d| {
                    if d.state.is_empty() {
                        "unknown".to_string()
                    } else {
                        d.state.to_ascii_lowercase()
                    }
                })
                .unwrap_or_else(|| "unknown".to_string());
            let st_tr = tr_sound(&st_raw);
            let info = tr_tpl(
                "Device format: {0}\nServer default: {1}\nStream state: {2}",
                "Формат пристрою: {0}\nТиповий на сервері: {1}\nСтан потоку: {2}",
            )
            .replace("{0}", dev_spec)
            .replace("{1}", srv_spec)
            .replace("{2}", &st_tr);
            draw_wrapped(
                surf,
                text,
                gx,
                cy + s(14, scale),
                gw,
                &info,
                11.0,
                scale,
                if enabled { pal.text_muted } else { pal.text_disabled },
            );
        }

        PropsTab::Listen => {
            let card_h = s(210, scale);
            draw_surface_card(surf, HitRect::new(ix, iy, iw, card_h), pal.card, pal.border, px1, pal, scale);

            let gx = ix + s(16, scale);
            let gw = iw - s(32, scale);
            let mut cy = iy + s(16, scale);

            let cb_r = draw_checkbox(
                surf,
                text,
                gx,
                cy,
                &tr_sound("Listen to this device"),
                ps.listen_checked,
                enabled,
                state_eq(ps.hover_hit, PropsHit::ListenCheck),
                pal,
                scale,
            );
            layout.hits.push((cb_r, PropsHit::ListenCheck));
            cy += cb_r.h + s(14, scale);

            let thr_en = enabled && ps.listen_checked;
            surf.draw_text(
                text,
                gx,
                cy + asc,
                gx + gw,
                &tr_sound("Playback through this device:"),
                11.5,
                scale,
                FontRole::UiRegular,
                if thr_en { pal.text } else { pal.text_disabled },
            );
            cy += lh + s(8, scale);

            let thr_lbl = if ps.through_sink.is_empty() {
                tr_sound("Default Playback Device").into_owned()
            } else if let Some(sn) = snap {
                sn.playback
                    .iter()
                    .find(|d| d.name == ps.through_sink)
                    .map(|d| format!("{} ({})", tr_sound(&d.title(&sn.cards)), d.controller(&sn.cards)))
                    .unwrap_or_else(|| ps.through_sink.clone())
            } else {
                ps.through_sink.clone()
            };
            let tr = HitRect::new(gx, cy, gw, s(28, scale));
            draw_combobox(
                surf,
                text,
                tr,
                &thr_lbl,
                pal,
                scale,
                thr_en,
                state_eq(ps.hover_hit, PropsHit::ThroughCombo),
            );
            layout.through_combo_rect = Some(tr);
            layout.hits.push((tr, PropsHit::ThroughCombo));
            cy += tr.h + s(14, scale);

            draw_wrapped(
                surf,
                text,
                gx,
                cy,
                gw,
                &tr_sound("Routes this input through a playback device via a tagged loopback module that this dialog manages cleanly (foreign modules are never touched)."),
                10.5,
                scale,
                if enabled { pal.text_muted } else { pal.text_disabled },
            );
        }
    }

    // Optional feedback message above footer
    if !ps.message.is_empty() {
        let msg_y = fy - s(26, scale);
        let el = elide_text(text, &ps.message, iw, 10.5, scale, FontRole::UiRegular);
        surf.draw_text(text, ix, msg_y + asc, ix + iw, &el, 10.5, scale, FontRole::UiRegular, pal.amber);
    }

    // Bottom OK / Cancel / Apply pill buttons
    let apply_en = !ps.dirty.is_empty() && !ps.gone;
    draw_pill_button(
        surf,
        text,
        ok_r,
        &ok_lbl,
        pal,
        scale,
        PillStyle::Primary,
        true,
        state_eq(ps.hover_hit, PropsHit::OkBtn),
        state_eq(ps.pressed_hit, PropsHit::OkBtn),
    );
    draw_pill_button(
        surf,
        text,
        cancel_r,
        &cancel_lbl,
        pal,
        scale,
        PillStyle::Secondary,
        true,
        state_eq(ps.hover_hit, PropsHit::CancelBtn),
        state_eq(ps.pressed_hit, PropsHit::CancelBtn),
    );
    draw_pill_button(
        surf,
        text,
        apply_r,
        &apply_lbl,
        pal,
        scale,
        PillStyle::Secondary,
        apply_en,
        state_eq(ps.hover_hit, PropsHit::ApplyBtn),
        state_eq(ps.pressed_hit, PropsHit::ApplyBtn),
    );
    layout.hits.push((ok_r, PropsHit::OkBtn));
    layout.hits.push((cancel_r, PropsHit::CancelBtn));
    layout.hits.push((apply_r, PropsHit::ApplyBtn));

    layout
}

fn state_eq<T: PartialEq>(opt: Option<T>, target: T) -> bool {
    opt.as_ref() == Some(&target)
}
