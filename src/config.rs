use std::{
    collections::BTreeMap,
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use serde::Deserialize;
use smithay::reexports::rustix;
use smithay::{
    input::keyboard::{Keysym, ModifiersState, keysyms, xkb},
    utils::Transform,
};

/// Drop-in directory beside `config.toml`. Every `*.toml` in it applies over the
/// user's config in filename order, which is how a settings GUI changes values
/// without ever writing - or reformatting - a hand-edited file.
///
/// A drop-in takes over each section it names *whole* (see [`replace_sections`]),
/// so deleting this directory returns every section to `config.toml` exactly as
/// its author left it.
const OVERLAY_DIR: &str = "config.d";
pub(crate) const NUMBERED_SCRATCHPAD_COUNT: usize = 9;
pub(crate) const NUMBERED_SCRATCHPAD_PREFIX: &str = "__paw2_numbered_";

/// What Paw2 runs with no configuration: the base layer of every merge, the
/// config a first run writes, and what it falls back to when the user's config
/// cannot be parsed. Deliberately no more than enough to not be stuck - move
/// between windows and workspaces, open a terminal, close a window, log out.
///
/// Everything else stays off until a config turns it on. `EXAMPLE.toml` at the
/// repo root is the annotated reference for what can be turned on; it is
/// documentation, not what Paw2 ships as settings.
///
/// The `Default` impls below have to produce exactly this, because a
/// `config.d/` drop-in that owns a section whole never sees this text.
/// `the_fallback_and_the_compiled_defaults_agree` holds the two together.
const FALLBACK_CONFIG: &str = r#"# Paw2's built-in fallback: enough to move around, open a terminal and log
# out again. Almost everything Paw2 can do beyond this is off until you turn it
# on here - gaps, rounded corners, blur, shadows, animations, the overview,
# scratchpads, and the rest of the keybindings.
#
# The exceptions are the two sections at the bottom. Primary selection and
# fullscreen scanout are not decoration: a session missing them reads as
# broken rather than as minimal.
#
# The annotated reference for all of it is /usr/share/doc/paw2/EXAMPLE.toml.

[bindings]
focus_left = ["Super+h", "Super+Left"]
focus_right = ["Super+l", "Super+Right"]
focus_up = ["Super+k", "Super+Up"]
focus_down = ["Super+j", "Super+Down"]
swap_left = ["Super+Shift+h", "Super+Shift+Left"]
swap_right = ["Super+Shift+l", "Super+Shift+Right"]
swap_up = ["Super+Shift+k", "Super+Shift+Up"]
swap_down = ["Super+Shift+j", "Super+Shift+Down"]
close_window = ["Super+q", "Super+BackSpace"]
quit = ["Super+Shift+Escape"]

# Triggers mapped to argv arrays, launched on press.
[bindings.commands]
"Super+Return" = ["kitty", "--single-instance"]

# Nine workspaces per monitor. switch and move take exactly nine lists each.
[bindings.workspace]
switch = [
  ["Super+1"], ["Super+2"], ["Super+3"],
  ["Super+4"], ["Super+5"], ["Super+6"],
  ["Super+7"], ["Super+8"], ["Super+9"],
]
move = [
  ["Super+Shift+1"], ["Super+Shift+2"], ["Super+Shift+3"],
  ["Super+Shift+4"], ["Super+Shift+5"], ["Super+Shift+6"],
  ["Super+Shift+7"], ["Super+Shift+8"], ["Super+Shift+9"],
]

[input]
focus_follows_mouse = false
middle_click_paste = true

[backend]
direct_scanout = true

# Empty, so every colour comes from its own section. Present so a settings tool
# reading the effective config over IPC can tell this Paw2 understands it.
[colors]
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    SwapLeft,
    SwapRight,
    SwapUp,
    SwapDown,
    ConsumeOrExpelLeft,
    ConsumeOrExpelRight,
    TabGroupLeft,
    TabGroupRight,
    PreviousTab,
    NextTab,
    TabGroupDrag,
    CycleColumnWidth,
    CycleLayout,
    SwitchLayout(LayoutMode),
    DecreaseColumnWidth,
    IncreaseColumnWidth,
    DecreaseRowHeight,
    IncreaseRowHeight,
    DecreaseMasterCount,
    IncreaseMasterCount,
    ToggleFloating,
    MinimizeWindow,
    RestoreMinimized,
    CloseWindow,
    ToggleFullscreen,
    ToggleOverview,
    ToggleScratchpad(usize),
    ToggleNumberedScratchpad(usize),
    AssignNumberedScratchpad(usize),
    ToggleScratchpadOverview,
    FocusMonitorLeft,
    FocusMonitorRight,
    FocusMonitorUp,
    FocusMonitorDown,
    MoveToMonitorLeft,
    MoveToMonitorRight,
    MoveToMonitorUp,
    MoveToMonitorDown,
    SwitchWorkspace(usize),
    MoveToWorkspace(usize),
    PreviousWorkspace,
    NextWorkspace,
    MoveToPreviousWorkspace,
    MoveToNextWorkspace,
    LaunchCommand(usize),
    Quit,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    Scrolling,
    Dwindle,
    MasterStack,
    Monocle,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScratchpadEdge {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

/// Where the scratchpad overview strip sits, and which way it scrolls.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScratchpadOverviewPosition {
    #[default]
    Centered,
    Top,
    Bottom,
    Left,
    Right,
}

impl ScratchpadOverviewPosition {
    /// Left and right stack the cards down the screen; the rest run across it.
    pub fn horizontal(self) -> bool {
        !matches!(self, Self::Left | Self::Right)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScratchpadConfig {
    pub name: String,
    pub command: Vec<String>,
    pub app_id: String,
    pub edge: ScratchpadEdge,
    pub size: [f64; 2],
    pub position: Option<[f64; 2]>,
    pub margin: i32,
}

impl LayoutMode {
    /// The name this layout is written as in the config, which is also the name
    /// the control socket reports and accepts.
    pub fn name(self) -> &'static str {
        match self {
            Self::Scrolling => "scrolling",
            Self::Dwindle => "dwindle",
            Self::MasterStack => "master_stack",
            Self::Monocle => "monocle",
        }
    }
}

/// Every field defaults, so a `config.d/` drop-in that owns `[layout]` may name
/// only the keys it has a control for. Unlike the cosmetic sections these
/// defaults are not "off": a layout has to place windows somewhere, and
/// `enabled_layouts` may not be empty.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutConfig {
    pub enabled_layouts: Vec<LayoutMode>,
    /// The layout a workspace starts in. One of `enabled_layouts`.
    pub default: LayoutMode,
    pub tab_grouping: bool,
    pub scrolling: ScrollingConfig,
    pub master_stack: MasterStackConfig,
    pub dwindle: DwindleConfig,
    pub monocle: MonocleConfig,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            enabled_layouts: default_enabled_layouts(),
            default: LayoutMode::Scrolling,
            tab_grouping: false,
            scrolling: ScrollingConfig::default(),
            master_stack: MasterStackConfig::default(),
            dwindle: DwindleConfig::default(),
            monocle: MonocleConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScrollingConfig {
    /// Default fraction of the output width a column takes.
    pub column_width: f64,
    /// Widths `cycle_column_width` steps through.
    pub preset_column_widths: Vec<f64>,
    pub center_focused_column: bool,
    /// A workspace's only tiled window spans the whole output, whatever its
    /// column width. `appearance.smart_gaps` implies it.
    pub lone_window_full_width: bool,
}

impl Default for ScrollingConfig {
    fn default() -> Self {
        Self {
            column_width: 0.6,
            preset_column_widths: default_preset_column_widths(),
            center_focused_column: false,
            lone_window_full_width: false,
        }
    }
}

/// Which side of the output the master area takes.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MasterPosition {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl MasterPosition {
    /// Master and stack sit one above the other rather than side by side.
    pub fn transposed(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }

    /// The master area is at the far end of its axis.
    pub fn mirrored(self) -> bool {
        matches!(self, Self::Right | Self::Bottom)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MasterStackConfig {
    /// The master area's share of the output, until a workspace is resized.
    pub master_ratio: f64,
    /// How many windows start in the master area.
    pub master_count: u8,
    pub position: MasterPosition,
}

impl Default for MasterStackConfig {
    fn default() -> Self {
        Self {
            master_ratio: 0.6,
            master_count: 1,
            position: MasterPosition::Left,
        }
    }
}

/// Which way each dwindle split cuts.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DwindleSplit {
    /// Side by side, then one above the other, and so on.
    #[default]
    Alternate,
    /// Across the longer side of the space being split, so windows stay
    /// closest to square - side by side first on a wide output.
    Longest,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DwindleConfig {
    /// Each new split's share for the window it makes room for.
    pub split_ratio: f64,
    pub split: DwindleSplit,
}

impl Default for DwindleConfig {
    fn default() -> Self {
        Self {
            split_ratio: 0.5,
            split: DwindleSplit::Alternate,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MonocleConfig {
    /// Keep `appearance.gaps` around the window; false fills the output.
    pub gaps: bool,
}

impl Default for MonocleConfig {
    fn default() -> Self {
        Self { gaps: true }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppearanceConfig {
    pub gaps: i32,
    /// A workspace's only tiled window takes its whole area: no gaps around
    /// it and no focus ring.
    pub smart_gaps: bool,
    pub focus_ring_width: i32,
    pub focus_ring_color: [f32; 4],
    pub corner_radius: i32,
    /// Optional explicit window shadow toggle (`None` follows `shadow_radius > 0`).
    pub shadow: Option<bool>,
    pub shadow_radius: i32,
    /// Premultiplied, so the shader can blend it without a second multiply.
    pub shadow_color: [f32; 4],
    pub shadow_offset_x: i32,
    pub shadow_offset_y: i32,
    /// Workspace card shadows in the compositor overview.
    pub overview_shadows: bool,
    pub blur: bool,
    pub blur_radius: i32,
    /// Optional per-target blur overrides (`None` inherits `blur` / `blur_radius`).
    pub window_blur: Option<bool>,
    pub window_blur_radius: Option<i32>,
    pub shell_blur: Option<bool>,
    pub shell_blur_radius: Option<i32>,
    pub transparency: bool,
    pub opacity: f32,
    /// Bars Paw2 draws above windows that let it decorate them.
    pub titlebars: bool,
    pub titlebar_height: i32,
    /// An unfocused bar; the focused one takes `focus_ring_color`.
    pub titlebar_color: [f32; 4],
}

impl AppearanceConfig {
    pub const DEFAULT_SHADOW_RADIUS: i32 = 12;

    /// Effective blur radius for app windows.
    pub fn effective_window_blur_radius(&self) -> i32 {
        self.window_blur_radius.unwrap_or(self.blur_radius)
    }

    /// Effective blur radius for shell/layer surfaces.
    pub fn effective_shell_blur_radius(&self) -> i32 {
        self.shell_blur_radius.unwrap_or(self.blur_radius)
    }

    /// Whether app windows should receive compositor backdrop blur.
    pub fn window_blur_enabled(&self) -> bool {
        self.window_blur.unwrap_or(self.blur) && self.effective_window_blur_radius() > 0
    }

    /// Whether shell/layer surfaces should receive compositor backdrop blur.
    pub fn shell_blur_enabled(&self) -> bool {
        self.shell_blur.unwrap_or(self.blur) && self.effective_shell_blur_radius() > 0
    }

    /// Blur needs at least one target enabled with a non-zero radius to be worth compiling.
    pub fn blur_enabled(&self) -> bool {
        self.window_blur_enabled() || self.shell_blur_enabled()
    }

    /// Effective window shadow radius. When `shadow = true` and `shadow_radius = 0`,
    /// falls back to `DEFAULT_SHADOW_RADIUS` so enabling the toggle works immediately.
    pub fn effective_shadow_radius(&self) -> i32 {
        match self.shadow {
            Some(false) => 0,
            Some(true) => {
                if self.shadow_radius > 0 {
                    self.shadow_radius
                } else {
                    Self::DEFAULT_SHADOW_RADIUS
                }
            }
            None => self.shadow_radius,
        }
    }

    /// A shadow needs somewhere to fall and something to fall in.
    pub fn shadow_enabled(&self) -> bool {
        self.effective_shadow_radius() > 0 && self.shadow_color[3] > 0.0
    }

    /// Window opacity actually in effect; exactly 1.0 while transparency is off.
    pub fn window_opacity(&self) -> f32 {
        if self.transparency { self.opacity } else { 1.0 }
    }
}

/// Position and fade timing. `slowdown` is folded into `duration` at parse time
/// so only one value reaches the renderer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimationConfig {
    pub enabled: bool,
    pub duration: Duration,
}

/// How the overview draws itself: how far the workspaces shrink, and what shows
/// through around them once they no longer cover the output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverviewConfig {
    pub zoom: f64,
    pub backdrop_color: [f32; 4],
    pub scratchpad_position: ScratchpadOverviewPosition,
}

impl AnimationConfig {
    /// Animations need both the switch and a non-zero duration to be visible.
    pub fn active(&self) -> bool {
        self.enabled && !self.duration.is_zero()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct InputConfig {
    pub focus_follows_mouse: bool,
    pub middle_click_paste: bool,
    /// Highlighted text goes on the clipboard as well as the primary selection.
    pub copy_on_select: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            focus_follows_mouse: false,
            // Primary selection is what every other desktop does; a session
            // that silently lost middle-click paste reads as broken, not as
            // minimal. It sits with `direct_scanout` on the short list of
            // defaults that are not decoration.
            middle_click_paste: true,
            copy_on_select: false,
        }
    }
}

/// Which clients may watch the clipboard.
///
/// Window titles and per-window capture are not configured here: they follow
/// where a client is installed. See `state::client_trust`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecurityConfig {
    /// Empty by default, and it must stay that way. `ext-data-control-v1` sees
    /// every copy as it happens, password manager included, so a clipboard
    /// history tool is worth having and worth opting into.
    pub clipboard_clients: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawSecurity {
    clipboard_clients: Vec<String>,
    /// Replaced by install-location trust. Still accepted, and ignored with a
    /// warning, so an older config keeps loading instead of falling back.
    privileged_clients: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct Config {
    pub layout: LayoutConfig,
    pub appearance: AppearanceConfig,
    pub animations: AnimationConfig,
    pub overview: OverviewConfig,
    pub input: InputConfig,
    pub theme: ThemeConfig,
    pub backend: BackendConfig,
    pub security: SecurityConfig,
    pub monitors: Vec<MonitorConfig>,
    pub autostart: Vec<Vec<String>>,
    pub scratchpads: Vec<ScratchpadConfig>,
    pub binding_commands: Vec<Vec<String>>,
    bindings: Vec<(Binding, Action)>,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    pub cursor_theme: Option<String>,
    pub cursor_size: Option<u16>,
    pub icon_theme: Option<String>,
    pub gtk_theme: Option<String>,
    pub qt_style: Option<String>,
    /// `QT_QPA_PLATFORMTHEME` for Qt apps, such as "qt5ct" or "qt6ct". Unset
    /// keeps "gtk3" whenever `icon_theme` or `font` is set, so Qt apps follow them.
    pub qt_platform_theme: Option<String>,
    pub font: Option<String>,
    /// A fontconfig family for titlebar and tab text. Unlike `font` it applies
    /// live; unset falls back to `font`'s family, then the bundled Noto Sans.
    pub titlebar_font: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BackendConfig {
    pub direct_scanout: bool,
    pub drm_device: Option<PathBuf>,
    pub connector: Option<String>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            direct_scanout: true,
            drm_device: None,
            connector: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MonitorConfig {
    pub connector: String,
    #[serde(default)]
    pub focus_at_startup: bool,
    #[serde(default)]
    pub resolution: Option<[u16; 2]>,
    #[serde(default)]
    pub refresh: Option<f64>,
    #[serde(default)]
    pub position: Option<[i32; 2]>,
    #[serde(default = "default_monitor_scale")]
    pub scale: f64,
    /// Parsed by serde rather than after the fact, which is what lets this be
    /// the deserialised type and not a second `Raw` one. The wording of an
    /// unknown transform is unchanged; toml adds the key path under it.
    #[serde(default, deserialize_with = "transform")]
    pub transform: Transform,
    #[serde(default)]
    pub vrr: VrrPolicy,
}

fn transform<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Transform, D::Error> {
    let value = String::deserialize(deserializer)?;
    parse_transform(&value).map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum VrrPolicy {
    Never,
    #[default]
    Automatic,
    Always,
}

impl VrrPolicy {
    pub fn enabled(self, fullscreen: bool) -> bool {
        match self {
            Self::Never => false,
            Self::Automatic => fullscreen,
            Self::Always => true,
        }
    }
}

impl Config {
    pub fn startup_monitor(&self) -> Option<&str> {
        self.monitors
            .iter()
            .find(|monitor| monitor.focus_at_startup)
            .map(|monitor| monitor.connector.as_str())
    }

    pub fn action(&self, modifiers: &ModifiersState, keysym: Keysym) -> Option<Action> {
        self.triggered(modifiers, BindingTrigger::Key(keysym))
    }

    pub fn wheel_action(
        &self,
        modifiers: &ModifiersState,
        direction: ScrollDirection,
    ) -> Option<Action> {
        self.triggered(modifiers, BindingTrigger::Wheel(direction))
    }

    pub fn tab_group_drag(&self, modifiers: &ModifiersState, button: u32) -> bool {
        self.triggered(modifiers, BindingTrigger::Button(button)) == Some(Action::TabGroupDrag)
    }

    fn triggered(&self, modifiers: &ModifiersState, trigger: BindingTrigger) -> Option<Action> {
        self.bindings.iter().find_map(|(binding, action)| {
            (binding.trigger == trigger
                && binding.matches_modifiers(modifiers)
                && (self.layout.tab_grouping || !action.is_tab_grouping()))
            .then_some(*action)
        })
    }

    pub fn apply_runtime(&mut self, updated: Self) -> bool {
        let restart_required = self.backend != updated.backend
            || monitors_require_restart(&self.monitors, &updated.monitors)
            || self.autostart != updated.autostart
            || self.security != updated.security
            || theme_requires_restart(&self.theme, &updated.theme);
        self.layout = updated.layout;
        self.appearance = updated.appearance;
        self.animations = updated.animations;
        self.overview = updated.overview;
        self.input = updated.input;
        self.theme.cursor_theme = updated.theme.cursor_theme;
        self.theme.cursor_size = updated.theme.cursor_size;
        self.theme.icon_theme = updated.theme.icon_theme;
        self.theme.gtk_theme = updated.theme.gtk_theme;
        self.theme.titlebar_font = updated.theme.titlebar_font;
        apply_live_monitor_fields(&mut self.monitors, &updated.monitors);
        self.binding_commands = updated.binding_commands;
        self.scratchpads = updated.scratchpads;
        self.bindings = updated.bindings;
        restart_required
    }
}

impl Action {
    fn is_tab_grouping(self) -> bool {
        matches!(
            self,
            Self::TabGroupLeft
                | Self::TabGroupRight
                | Self::PreviousTab
                | Self::NextTab
                | Self::TabGroupDrag
        )
    }
}

fn theme_requires_restart(current: &ThemeConfig, updated: &ThemeConfig) -> bool {
    current.qt_style != updated.qt_style
        || current.qt_platform_theme != updated.qt_platform_theme
        || current.font != updated.font
}

fn monitors_require_restart(current: &[MonitorConfig], updated: &[MonitorConfig]) -> bool {
    let left_common = current
        .iter()
        .filter(|m| updated.iter().any(|u| u.connector == m.connector))
        .map(|m| m.connector.as_str());
    let right_common = updated
        .iter()
        .filter(|m| current.iter().any(|c| c.connector == m.connector))
        .map(|m| m.connector.as_str());
    if !left_common.eq(right_common) {
        return true;
    }

    current.iter().any(|old| {
        let new = updated.iter().find(|u| u.connector == old.connector);
        monitor_restart_fields(Some(old)) != monitor_restart_fields(new)
    }) || updated.iter().any(|new| {
        !current.iter().any(|c| c.connector == new.connector)
            && monitor_restart_fields(None) != monitor_restart_fields(Some(new))
    })
}

fn monitor_restart_fields(monitor: Option<&MonitorConfig>) -> (bool, VrrPolicy) {
    monitor.map_or((false, VrrPolicy::Automatic), |monitor| {
        (monitor.focus_at_startup, monitor.vrr)
    })
}

/// Copy only the monitor fields supported at runtime. Existing entries retain
/// restart-only state; a live-only entry can still be added for an active output.
fn apply_live_monitor_fields(current: &mut Vec<MonitorConfig>, updated: &[MonitorConfig]) {
    current.retain_mut(|monitor| {
        if let Some(updated) = updated
            .iter()
            .find(|candidate| candidate.connector == monitor.connector)
        {
            monitor.resolution = updated.resolution;
            monitor.refresh = updated.refresh;
            monitor.position = updated.position;
            monitor.scale = updated.scale;
            monitor.transform = updated.transform;
            true
        } else {
            monitor.resolution = None;
            monitor.refresh = None;
            monitor.position = None;
            monitor.scale = 1.0;
            monitor.transform = Transform::Normal;
            monitor_restart_fields(Some(monitor)) != monitor_restart_fields(None)
        }
    });
    for monitor in updated {
        if current
            .iter()
            .any(|candidate| candidate.connector == monitor.connector)
        {
            continue;
        }
        current.push(MonitorConfig {
            connector: monitor.connector.clone(),
            focus_at_startup: false,
            resolution: monitor.resolution,
            refresh: monitor.refresh,
            position: monitor.position,
            scale: monitor.scale,
            transform: monitor.transform,
            vrr: VrrPolicy::Automatic,
        });
    }
}

/// Merge `overlay` into `base`, key by key.
///
/// This is how `config.toml` lands on the compiled defaults: tables merge, so a
/// hand-written section only has to name what it changes. Everything else
/// replaces, arrays included: `enabled_layouts`, `preset_column_widths`, the
/// keybind lists and `[[monitors]]` are complete statements rather than
/// additions, and appending to them would produce configs nobody asked for.
///
/// `config.d/` drop-ins do not come through here - see [`replace_sections`].
fn merge(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Overlay a `config.d/` drop-in onto `base`, replacing each section it names
/// whole rather than merging into it key by key.
///
/// A drop-in is generated by a settings UI, and a section it writes is a section
/// it owns. Mixing its `[appearance]` into the user's key by key leaves a
/// coupled rule like `focus_ring_width <= gaps` with two writers and no single
/// one able to keep it - which is exactly how a settings slider once refused
/// every later edit. One section, one owner. It also means deleting `config.d/`
/// hands every section back to `config.toml` precisely as its author left it.
fn replace_sections(base: &mut toml::Value, drop_in: toml::Value) {
    if let (toml::Value::Table(base), toml::Value::Table(drop_in)) = (base, drop_in) {
        for (section, value) in drop_in {
            base.insert(section, value);
        }
    }
}

/// Watches every file feeding the merged config and re-reads them as a set.
pub struct ConfigWatcher {
    path: PathBuf,
    /// Each layer's text in merge order. Compared verbatim so that saving a
    /// file without changing it does not churn the compositor.
    sources: Vec<String>,
    /// The merged document behind the live `Config`. Kept so the IPC layer can
    /// hand a settings tool the effective config without a second copy of the defaults.
    document: toml::Value,
}

impl ConfigWatcher {
    /// The files that feed the merge, lowest precedence first: `config.toml`,
    /// then every `config.d/*.toml` in filename order.
    ///
    /// The drop-in directory is what lets a settings GUI own one generated file
    /// without ever writing the config a user hand-edits.
    fn layers(&self) -> Vec<PathBuf> {
        let mut layers = vec![self.path.clone()];
        let Some(directory) = self.path.parent().map(|parent| parent.join(OVERLAY_DIR)) else {
            return layers;
        };
        // A missing drop-in directory is the normal case, not an error.
        let Ok(entries) = fs::read_dir(directory) else {
            return layers;
        };
        let mut overlays = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "toml")
            })
            .collect::<Vec<_>>();
        overlays.sort();
        layers.extend(overlays);
        layers
    }

    /// Every layer's text, in merge order.
    ///
    /// Split from [`Self::merge_sources`] so [`Self::reload`] can cache what it
    /// read *before* anything parses it: a config that does not parse must be
    /// reported once, not on every poll for as long as it stays broken.
    fn read_sources(layers: &[PathBuf]) -> io::Result<Vec<String>> {
        layers
            .iter()
            .map(|layer| {
                fs::read_to_string(layer)
                    .map_err(|error| invalid_data(layer, format!("could not read config: {error}")))
            })
            .collect()
    }

    /// Merge every layer over the compiled fallback.
    ///
    /// Starting from `FALLBACK_CONFIG` rather than an empty document is what
    /// keeps the fallback bindings alive under a config that never mentions
    /// them, and it means the merged document is the effective config - which
    /// is what a settings tool is handed over IPC.
    fn merge_sources(layers: &[PathBuf], sources: &[String]) -> io::Result<toml::Value> {
        let mut document = fallback_document().clone();
        for (index, (layer, source)) in layers.iter().zip(sources).enumerate() {
            let overlay = toml::from_str(source)
                .map_err(|error: toml::de::Error| invalid_data(layer, error.to_string()))?;
            // `config.toml` is the base layer and merges key by key, so a partial
            // hand-written section still inherits the compiled defaults around it.
            // Everything after it is a `config.d/` drop-in, which owns whole
            // sections - see `replace_sections`.
            if index == 0 {
                merge(&mut document, overlay);
            } else {
                replace_sections(&mut document, overlay);
            }
        }
        Ok(document)
    }

    fn read(layers: &[PathBuf]) -> io::Result<(toml::Value, Vec<String>)> {
        let sources = Self::read_sources(layers)?;
        Ok((Self::merge_sources(layers, &sources)?, sources))
    }

    /// Watch the directories holding every layer, so an edit is picked up
    /// when it lands instead of on the next poll.
    ///
    /// Directories rather than files: editors and settings tools save by
    /// renaming a new file over the old one, which a watch on the old file
    /// would never see. Call again after each event - `config.d/` may only
    /// have been created since, and re-adding an existing watch is a no-op.
    pub fn watch(&self, inotify: impl rustix::fd::AsFd) {
        use rustix::fs::inotify::{WatchFlags, add_watch};
        let flags = WatchFlags::CLOSE_WRITE
            | WatchFlags::MOVED_TO
            | WatchFlags::MOVED_FROM
            | WatchFlags::CREATE
            | WatchFlags::DELETE;
        let Some(directory) = self.path.parent() else {
            return;
        };
        for directory in [directory.to_path_buf(), directory.join(OVERLAY_DIR)] {
            // A missing config.d/ is the normal case.
            let _ = add_watch(&inotify, &directory, flags);
        }
    }

    /// The merged config as it was last parsed successfully.
    pub fn document(&self) -> &toml::Value {
        &self.document
    }

    pub fn reload(&mut self) -> io::Result<Option<Config>> {
        let layers = self.layers();
        // Compared by content, not by mtime. A layer can be rewritten with an
        // older or preserved timestamp - `cp -p`, `rsync --times`, a `git
        // checkout` - and a gate keyed on the newest mtime would call that no
        // change and never reload. Reading three small page-cached files on a
        // slow fallback poll is not worth a class of missed edits.
        let sources = Self::read_sources(&layers)?;
        if sources == self.sources {
            return Ok(None);
        }
        // Cached before the parse, so text that does not parse is reported once
        // rather than on every poll until the user fixes it.
        self.sources = sources;
        let document = Self::merge_sources(&layers, &self.sources)?;
        let config =
            parse_value(document.clone()).map_err(|error| blame(&layers, &self.sources, error))?;
        // Only now: `document()` is what Paw2 is running, and a rejected save
        // must leave the last config that parsed on show, not its own values
        // under a banner saying they were refused.
        self.document = document;
        Ok(Some(config))
    }

    /// Parse `config.toml` alone, ignoring `config.d/`.
    ///
    /// A drop-in is generated by a settings tool. A value it rejects would
    /// otherwise cost the session the whole config, `autostart` included, so
    /// the panel that would show the error - usually autostarted itself - is
    /// the one thing that cannot start. Keeping the hand-written layer breaks that circle.
    ///
    /// `sources` holds the text the failed [`Self::reload`] rejected, so the
    /// next edit to the drop-in - and only an edit - retries the full merge.
    fn base_only(&mut self) -> io::Result<Config> {
        let layers = [self.path.clone()];
        let (document, sources) = Self::read(&layers)?;
        let config =
            parse_value(document.clone()).map_err(|error| blame(&layers, &sources, error))?;
        self.document = document;
        Ok(config)
    }
}

/// Name the layer that broke validation in the error from it.
///
/// Validation runs on the merged document, which carries no record of which
/// layer supplied a given key. So merge the layers one at a time and name the
/// first one whose addition fails - a typo in config.toml is then never pinned
/// on a drop-in, and a settings tool can tell its own write apart from someone
/// else's broken hand edit. Only runs on failure, so the extra merges are free
/// in the normal case.
fn blame(layers: &[PathBuf], sources: &[String], error: String) -> io::Error {
    if layers.len() <= 1 {
        return invalid_data(&layers[0], error);
    }
    let mut document = fallback_document().clone();
    for (index, (layer, source)) in layers.iter().zip(sources).enumerate() {
        let Ok(overlay) = toml::from_str(source) else {
            return invalid_data(layer, error);
        };
        if index == 0 {
            merge(&mut document, overlay);
        } else {
            replace_sections(&mut document, overlay);
        }
        if parse_value(document.clone()).is_err() {
            return invalid_data(layer, error);
        }
    }
    invalid_data(&layers[layers.len() - 1], error)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    ctrl: bool,
    alt: bool,
    shift: bool,
    logo: bool,
    trigger: BindingTrigger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingTrigger {
    Key(Keysym),
    Wheel(ScrollDirection),
    Button(u32),
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollDirection {
    Up,
    Down,
}

impl Binding {
    fn parse(value: &str) -> Result<Self, String> {
        let mut parts = value.split('+').peekable();
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut logo = false;
        let mut trigger = None;

        while let Some(part) = parts.next() {
            if part.is_empty() {
                return Err(format!("invalid empty component in binding `{value}`"));
            }

            if parts.peek().is_none() {
                trigger = Some(if part.eq_ignore_ascii_case("wheelscrollup") {
                    BindingTrigger::Wheel(ScrollDirection::Up)
                } else if part.eq_ignore_ascii_case("wheelscrolldown") {
                    BindingTrigger::Wheel(ScrollDirection::Down)
                } else if part.eq_ignore_ascii_case("mouseleft") {
                    BindingTrigger::Button(BTN_LEFT)
                } else if part.eq_ignore_ascii_case("mouseright") {
                    BindingTrigger::Button(BTN_RIGHT)
                } else if part.eq_ignore_ascii_case("mousemiddle") {
                    BindingTrigger::Button(BTN_MIDDLE)
                } else {
                    let keysym = xkb::keysym_from_name(part, xkb::KEYSYM_CASE_INSENSITIVE);
                    if keysym.raw() == keysyms::KEY_NoSymbol {
                        return Err(format!("unknown key `{part}` in binding `{value}`"));
                    }
                    BindingTrigger::Key(keysym)
                });
                break;
            }

            let modifier = if part.eq_ignore_ascii_case("ctrl")
                || part.eq_ignore_ascii_case("control")
            {
                &mut ctrl
            } else if part.eq_ignore_ascii_case("alt") {
                &mut alt
            } else if part.eq_ignore_ascii_case("shift") {
                &mut shift
            } else if part.eq_ignore_ascii_case("super") || part.eq_ignore_ascii_case("logo") {
                &mut logo
            } else {
                return Err(format!("unknown modifier `{part}` in binding `{value}`"));
            };
            if std::mem::replace(modifier, true) {
                return Err(format!("duplicate modifier `{part}` in binding `{value}`"));
            }
        }

        Ok(Self {
            ctrl,
            alt,
            shift,
            logo,
            trigger: trigger.ok_or_else(|| format!("binding `{value}` has no trigger"))?,
        })
    }

    fn matches_modifiers(&self, modifiers: &ModifiersState) -> bool {
        self.ctrl == modifiers.ctrl
            && self.alt == modifiers.alt
            && self.shift == modifiers.shift
            && self.logo == modifiers.logo
            && !modifiers.iso_level3_shift
            && !modifiers.iso_level5_shift
    }
}

/// `[layout]` as written. The scrolling keys once sat directly in `[layout]`;
/// they still parse there, but `[layout.scrolling]` wins and a warning says so.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawLayout {
    enabled_layouts: Vec<LayoutMode>,
    default: Option<LayoutMode>,
    tab_grouping: bool,
    scrolling: RawScrolling,
    master_stack: MasterStackConfig,
    dwindle: DwindleConfig,
    monocle: MonocleConfig,
    // The scrolling keys' old home.
    column_width: Option<f64>,
    preset_column_widths: Option<Vec<f64>>,
    center_focused_column: Option<bool>,
}

impl Default for RawLayout {
    fn default() -> Self {
        let defaults = LayoutConfig::default();
        Self {
            enabled_layouts: defaults.enabled_layouts,
            default: None,
            tab_grouping: defaults.tab_grouping,
            scrolling: RawScrolling::default(),
            master_stack: defaults.master_stack,
            dwindle: defaults.dwindle,
            monocle: defaults.monocle,
            column_width: None,
            preset_column_widths: None,
            center_focused_column: None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawScrolling {
    column_width: Option<f64>,
    preset_column_widths: Option<Vec<f64>>,
    center_focused_column: Option<bool>,
    lone_window_full_width: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    layout: RawLayout,
    #[serde(default)]
    appearance: RawAppearance,
    #[serde(default)]
    input: InputConfig,
    #[serde(default)]
    theme: ThemeConfig,
    #[serde(default)]
    backend: BackendConfig,
    #[serde(default)]
    security: RawSecurity,
    #[serde(default)]
    monitors: Vec<MonitorConfig>,
    #[serde(default)]
    autostart: RawAutostart,
    #[serde(default)]
    animations: RawAnimations,
    #[serde(default)]
    overview: RawOverview,
    #[serde(default)]
    colors: RawColors,
    #[serde(default)]
    scratchpads: BTreeMap<String, RawScratchpad>,
    #[serde(default)]
    bindings: RawBindings,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawScratchpad {
    command: Vec<String>,
    app_id: String,
    edge: ScratchpadEdge,
    size: [f64; 2],
    position: Option<[f64; 2]>,
    margin: u16,
}

impl Default for RawScratchpad {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            app_id: String::new(),
            edge: ScratchpadEdge::Top,
            size: [75.0, 60.0],
            position: None,
            margin: 24,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawAppearance {
    gaps: u16,
    smart_gaps: bool,
    focus_ring_width: u16,
    focus_ring_color: String,
    corner_radius: u16,
    shadow: Option<bool>,
    shadow_radius: u16,
    shadow_color: String,
    shadow_opacity: f64,
    shadow_offset_x: i16,
    shadow_offset_y: i16,
    overview_shadows: bool,
    blur: bool,
    blur_radius: u16,
    window_blur: Option<bool>,
    window_blur_radius: Option<u16>,
    shell_blur: Option<bool>,
    shell_blur_radius: Option<u16>,
    transparency: bool,
    opacity: f64,
    titlebars: bool,
    titlebar_height: u16,
    titlebar_color: String,
}

impl Default for RawAppearance {
    fn default() -> Self {
        Self {
            gaps: 0,
            smart_gaps: false,
            focus_ring_width: 0,
            focus_ring_color: "#0b3d91".into(),
            corner_radius: 0,
            shadow: None,
            shadow_radius: 0,
            shadow_color: "#000000".into(),
            shadow_opacity: 0.45,
            shadow_offset_x: 0,
            shadow_offset_y: 4,
            overview_shadows: true,
            blur: false,
            blur_radius: 0,
            window_blur: None,
            window_blur_radius: None,
            shell_blur: None,
            shell_blur_radius: None,
            transparency: false,
            opacity: 1.0,
            titlebars: false,
            titlebar_height: 24,
            titlebar_color: "#1f1f24".into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawAnimations {
    enabled: bool,
    duration_ms: u16,
    slowdown: f64,
}

impl Default for RawAnimations {
    fn default() -> Self {
        Self {
            enabled: false,
            duration_ms: 150,
            slowdown: 1.0,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawOverview {
    zoom: f64,
    backdrop_color: String,
    scratchpad_position: ScratchpadOverviewPosition,
}

impl Default for RawOverview {
    fn default() -> Self {
        Self {
            zoom: 0.5,
            backdrop_color: "#1c1c1c".into(),
            scratchpad_position: ScratchpadOverviewPosition::Centered,
        }
    }
}

/// Palette overrides, kept apart from `[appearance]` and `[overview]` so a
/// theming tool can own this one section in its own `config.d/` drop-in and
/// leave the hand-written look sections alone. Each key, when set, wins over
/// the matching `*_color` key it names.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawColors {
    /// `appearance.focus_ring_color`
    focus_ring: Option<String>,
    /// `appearance.titlebar_color`
    titlebar: Option<String>,
    /// `appearance.shadow_color`
    shadow: Option<String>,
    /// `overview.backdrop_color`
    backdrop: Option<String>,
}

/// Parse `[colors] override` when it is set, else the section's own key.
fn color_with_override(
    override_value: &Option<String>,
    override_field: &str,
    value: &str,
    field: &str,
) -> Result<[f32; 4], String> {
    match override_value {
        Some(value) => parse_color(value, override_field),
        None => parse_color(value, field),
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct RawBindings {
    /// Action name to key list, validated against `DEFAULT_BINDINGS`.
    #[serde(flatten)]
    actions: BTreeMap<String, Vec<String>>,
    commands: BTreeMap<String, Vec<String>>,
    scratchpads: BTreeMap<String, String>,
    numbered_scratchpads: RawNumberedScratchpadBindings,
    workspace: RawWorkspaceBindings,
}

impl Default for RawBindings {
    fn default() -> Self {
        Self {
            actions: BTreeMap::new(),
            // The one command in the fallback, so a `config.d/` drop-in that
            // owns `[bindings]` cannot leave the session with no terminal.
            commands: BTreeMap::from([(
                "Super+Return".into(),
                vec!["kitty".into(), "--single-instance".into()],
            )]),
            scratchpads: BTreeMap::new(),
            numbered_scratchpads: RawNumberedScratchpadBindings::default(),
            workspace: RawWorkspaceBindings::default(),
        }
    }
}

/// Every directly bindable action: its config key and its fallback keys, space
/// separated. An action the config does not mention gets the keys listed here,
/// which for everything outside [`FALLBACK_CONFIG`]'s set is nothing at all -
/// unmentioned is unbound.
///
/// These have to stay in step with `FALLBACK_CONFIG`: that text is what a
/// `config.toml` merges over, and this column is what a `config.d/` drop-in
/// that owns `[bindings]` whole falls back to.
/// Every bindable action's config key and the keys it has when the config
/// does not mention it, for a settings UI to list. `workspace.*` covers the
/// unnumbered `[bindings.workspace]` actions; the numbered ones are lists of
/// nine and not single actions.
pub fn default_bindings() -> Vec<(&'static str, &'static [&'static str])> {
    DEFAULT_BINDINGS
        .iter()
        .map(|&(name, _, keys)| (name, keys))
        .chain([
            ("workspace.previous", [].as_slice()),
            ("workspace.next", [].as_slice()),
            ("workspace.move_previous", [].as_slice()),
            ("workspace.move_next", [].as_slice()),
        ])
        .collect()
}

#[rustfmt::skip]
const DEFAULT_BINDINGS: &[(&str, Action, &[&str])] = &[
    ("focus_left",                 Action::FocusLeft,                         &["Super+h", "Super+Left"]),
    ("focus_right",                Action::FocusRight,                        &["Super+l", "Super+Right"]),
    ("focus_up",                   Action::FocusUp,                           &["Super+k", "Super+Up"]),
    ("focus_down",                 Action::FocusDown,                         &["Super+j", "Super+Down"]),
    ("swap_left",                  Action::SwapLeft,                          &["Super+Shift+h", "Super+Shift+Left"]),
    ("swap_right",                 Action::SwapRight,                         &["Super+Shift+l", "Super+Shift+Right"]),
    ("swap_up",                    Action::SwapUp,                            &["Super+Shift+k", "Super+Shift+Up"]),
    ("swap_down",                  Action::SwapDown,                          &["Super+Shift+j", "Super+Shift+Down"]),
    ("consume_or_expel_left",      Action::ConsumeOrExpelLeft,                &[]),
    ("consume_or_expel_right",     Action::ConsumeOrExpelRight,               &[]),
    ("tab_group_left",             Action::TabGroupLeft,                      &[]),
    ("tab_group_right",            Action::TabGroupRight,                     &[]),
    ("previous_tab",               Action::PreviousTab,                       &[]),
    ("next_tab",                   Action::NextTab,                           &[]),
    ("tab_group_drag",             Action::TabGroupDrag,                      &[]),
    ("cycle_column_width",         Action::CycleColumnWidth,                  &[]),
    ("cycle_layout",               Action::CycleLayout,                       &[]),
    ("switch_layout_scrolling",    Action::SwitchLayout(LayoutMode::Scrolling), &[]),
    ("switch_layout_dwindle",      Action::SwitchLayout(LayoutMode::Dwindle), &[]),
    ("switch_layout_master_stack", Action::SwitchLayout(LayoutMode::MasterStack), &[]),
    ("switch_layout_monocle",      Action::SwitchLayout(LayoutMode::Monocle), &[]),
    ("decrease_column_width",      Action::DecreaseColumnWidth,               &[]),
    ("increase_column_width",      Action::IncreaseColumnWidth,               &[]),
    ("decrease_row_height",        Action::DecreaseRowHeight,                 &[]),
    ("increase_row_height",        Action::IncreaseRowHeight,                 &[]),
    ("decrease_master_count",      Action::DecreaseMasterCount,               &[]),
    ("increase_master_count",      Action::IncreaseMasterCount,               &[]),
    ("toggle_floating",            Action::ToggleFloating,                    &[]),
    ("minimize_window",            Action::MinimizeWindow,                    &[]),
    ("restore_minimized",          Action::RestoreMinimized,                  &[]),
    ("close_window",               Action::CloseWindow,                       &["Super+q", "Super+BackSpace"]),
    ("toggle_fullscreen",          Action::ToggleFullscreen,                  &[]),
    ("toggle_overview",            Action::ToggleOverview,                    &[]),
    ("toggle_scratchpad_overview", Action::ToggleScratchpadOverview,          &[]),
    ("focus_monitor_left",         Action::FocusMonitorLeft,                  &[]),
    ("focus_monitor_right",        Action::FocusMonitorRight,                 &[]),
    ("focus_monitor_up",           Action::FocusMonitorUp,                    &[]),
    ("focus_monitor_down",         Action::FocusMonitorDown,                  &[]),
    ("move_to_monitor_left",       Action::MoveToMonitorLeft,                 &[]),
    ("move_to_monitor_right",      Action::MoveToMonitorRight,                &[]),
    ("move_to_monitor_up",         Action::MoveToMonitorUp,                   &[]),
    ("move_to_monitor_down",       Action::MoveToMonitorDown,                 &[]),
    ("quit",                       Action::Quit,                              &["Super+Shift+Escape"]),
];

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawWorkspaceBindings {
    switch: Vec<Vec<String>>,
    r#move: Vec<Vec<String>>,
    previous: Vec<String>,
    next: Vec<String>,
    move_previous: Vec<String>,
    move_next: Vec<String>,
}

impl Default for RawWorkspaceBindings {
    fn default() -> Self {
        Self {
            switch: (1..=9)
                .map(|number| vec![format!("Super+{number}")])
                .collect(),
            r#move: (1..=9)
                .map(|number| vec![format!("Super+Shift+{number}")])
                .collect(),
            previous: Vec::new(),
            next: Vec::new(),
            move_previous: Vec::new(),
            move_next: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawNumberedScratchpadBindings {
    toggle: Vec<Vec<String>>,
    assign: Vec<Vec<String>>,
}

impl Default for RawNumberedScratchpadBindings {
    fn default() -> Self {
        Self {
            toggle: vec![Vec::new(); NUMBERED_SCRATCHPAD_COUNT],
            assign: vec![Vec::new(); NUMBERED_SCRATCHPAD_COUNT],
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAutostart {
    #[serde(default)]
    commands: Vec<Vec<String>>,
}

fn default_preset_column_widths() -> Vec<f64> {
    vec![0.33333, 0.5, 0.66667]
}

fn default_enabled_layouts() -> Vec<LayoutMode> {
    vec![
        LayoutMode::Scrolling,
        LayoutMode::Dwindle,
        LayoutMode::MasterStack,
        LayoutMode::Monocle,
    ]
}

fn default_monitor_scale() -> f64 {
    1.0
}

/// Load the config, plus the watcher that keeps it current and the reason the
/// user's config was not fully used, if it was not.
///
/// A broken config is not fatal. At runtime an invalid save already leaves the
/// last working settings active; at startup there are no working settings to
/// keep, so Paw2 drops layers instead. Exiting here would mean a display
/// manager returns the user to the greeter with the reason on a stderr nobody
/// will read - a whole session lost to a typo. Starting means they get a
/// desktop, the error reaches the log and any settings tool, and the watcher
/// picks up the fix as soon as it is saved.
///
/// Layers are dropped in the order that keeps the most of what a person wrote:
/// the full merge, then `config.toml` alone without a settings tool's generated
/// `config.d/`, then the compiled defaults.
pub fn load() -> io::Result<(Config, ConfigWatcher, Option<String>)> {
    let path = config_path()?;
    create_default(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "{}: could not create default config: {error}",
                path.display()
            ),
        )
    })?;
    let mut watcher = ConfigWatcher {
        path,
        sources: Vec::new(),
        document: toml::Value::Table(toml::Table::new()),
    };
    // A fresh watcher has no cached sources, so the change gate cannot
    // short-circuit here; this reads, and seeds them for the poll.
    let error = match watcher.reload() {
        Ok(config) => {
            return Ok((
                config.expect("a fresh watcher always reports the config as changed"),
                watcher,
                None,
            ));
        }
        Err(error) => error.to_string(),
    };
    match watcher.base_only() {
        Ok(config) => {
            tracing::error!(%error, "ignoring config.d/ and starting from config.toml");
            Ok((config, watcher, Some(error)))
        }
        Err(_) => {
            tracing::error!(%error, "starting with the default configuration");
            // What Paw2 is running, so a settings tool has something to show beside the
            // error rather than an empty document.
            watcher.document = fallback_document().clone();
            Ok((defaults(), watcher, Some(error)))
        }
    }
}

fn fallback_document() -> &'static toml::Value {
    static FALLBACK: OnceLock<toml::Value> = OnceLock::new();
    FALLBACK.get_or_init(|| {
        toml::from_str(FALLBACK_CONFIG).expect("the compiled default config is valid TOML")
    })
}

/// The compiled defaults, as a `Config`. Also the base layer of every merge,
/// so `parse(FALLBACK_CONFIG)` is already covered by the tests.
pub(crate) fn defaults() -> Config {
    parse_value(fallback_document().clone()).expect("the compiled default config is valid")
}

fn config_path() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
        && path.is_absolute()
    {
        return Ok(path.join("paw2/config.toml"));
    }

    env::var_os("HOME")
        .map(PathBuf::from)
        .map(|path| path.join(".config/paw2/config.toml"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME is set",
            )
        })
}

fn create_default(path: &Path) -> io::Result<()> {
    let directory = path.parent().unwrap();
    // Created even when the config already exists, so a settings GUI always has
    // somewhere to write and the drop-in mechanism is visible in a file manager.
    fs::create_dir_all(directory.join(OVERLAY_DIR))?;
    if path.exists() {
        return Ok(());
    }

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(FALLBACK_CONFIG.as_bytes()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// Parse a single config document. Production goes through `ConfigWatcher`,
/// which merges several; this is the one-document form the tests are written
/// against.
#[cfg(test)]
fn parse(source: &str) -> Result<Config, String> {
    parse_value(toml::from_str(source).map_err(|error: toml::de::Error| error.to_string())?)
}

/// A finite number inside `range`.
///
/// The bounds are `{:?}`-formatted so a whole number still reads as `1.0`
/// rather than `1`, which is how every one of these messages is worded.
fn parse_layout(raw: RawLayout) -> Result<LayoutConfig, String> {
    if raw.enabled_layouts.is_empty() {
        return Err("layout.enabled_layouts must not be empty".into());
    }
    if raw
        .enabled_layouts
        .iter()
        .enumerate()
        .any(|(index, layout)| raw.enabled_layouts[..index].contains(layout))
    {
        return Err("layout.enabled_layouts must not contain duplicates".into());
    }
    // Unset means the first layout in the cycle, so trimming `enabled_layouts`
    // never needs a matching edit here.
    let default = raw.default.unwrap_or(raw.enabled_layouts[0]);
    if !raw.enabled_layouts.contains(&default) {
        return Err(format!(
            "layout.default must be one of layout.enabled_layouts, not {}",
            default.name()
        ));
    }

    // The scrolling keys moved to [layout.scrolling] on 2026-10-27. Reading
    // them from [layout] is only for configs written before that, and can go
    // once a release or two has shipped the warning.
    let legacy = RawScrolling {
        column_width: raw.column_width,
        preset_column_widths: raw.preset_column_widths,
        center_focused_column: raw.center_focused_column,
        lone_window_full_width: None,
    };
    if legacy.column_width.is_some()
        || legacy.preset_column_widths.is_some()
        || legacy.center_focused_column.is_some()
    {
        tracing::warn!(
            "column_width, preset_column_widths and center_focused_column belong in [layout.scrolling] now; reading them from [layout] for the moment"
        );
    }
    let defaults = ScrollingConfig::default();
    let current = raw.scrolling;
    let scrolling = ScrollingConfig {
        column_width: current
            .column_width
            .or(legacy.column_width)
            .unwrap_or(defaults.column_width),
        preset_column_widths: current
            .preset_column_widths
            .or(legacy.preset_column_widths)
            .unwrap_or(defaults.preset_column_widths),
        center_focused_column: current
            .center_focused_column
            .or(legacy.center_focused_column)
            .unwrap_or(defaults.center_focused_column),
        lone_window_full_width: current
            .lone_window_full_width
            .unwrap_or(defaults.lone_window_full_width),
    };
    finite_in(
        "layout.scrolling.column_width",
        scrolling.column_width,
        0.1..=1.0,
    )?;
    if scrolling.preset_column_widths.is_empty()
        || scrolling
            .preset_column_widths
            .iter()
            .any(|width| !width.is_finite() || !(0.1..=1.0).contains(width))
    {
        return Err(
            "layout.scrolling.preset_column_widths must contain values between 0.1 and 1.0".into(),
        );
    }

    // The same bounds a split can be dragged or keyed to.
    finite_in(
        "layout.master_stack.master_ratio",
        raw.master_stack.master_ratio,
        0.1..=0.9,
    )?;
    if !(1..=16).contains(&raw.master_stack.master_count) {
        return Err("layout.master_stack.master_count must be between 1 and 16".into());
    }
    finite_in(
        "layout.dwindle.split_ratio",
        raw.dwindle.split_ratio,
        0.1..=0.9,
    )?;

    Ok(LayoutConfig {
        enabled_layouts: raw.enabled_layouts,
        default,
        tab_grouping: raw.tab_grouping,
        scrolling,
        master_stack: raw.master_stack,
        dwindle: raw.dwindle,
        monocle: raw.monocle,
    })
}

fn finite_in(field: &str, value: f64, range: std::ops::RangeInclusive<f64>) -> Result<(), String> {
    if !value.is_finite() || !range.contains(&value) {
        return Err(format!(
            "{field} must be between {:?} and {:?}",
            range.start(),
            range.end()
        ));
    }
    Ok(())
}

/// An upper bound on a size or a duration.
fn at_most<T: PartialOrd + std::fmt::Display>(
    field: &str,
    value: T,
    maximum: T,
) -> Result<(), String> {
    if value > maximum {
        return Err(format!("{field} must be at most {maximum}"));
    }
    Ok(())
}

/// A command must name something to run.
fn executable(field: &str, command: &[String]) -> Result<(), String> {
    if command.is_empty() || command[0].trim().is_empty() {
        return Err(format!("{field} must contain an executable"));
    }
    Ok(())
}

fn parse_value(document: toml::Value) -> Result<Config, String> {
    let raw: RawConfig = document
        .try_into()
        .map_err(|error: toml::de::Error| error.to_string())?;
    let layout = parse_layout(raw.layout)?;
    at_most("appearance.gaps", raw.appearance.gaps, 256)?;
    if raw.appearance.focus_ring_width > raw.appearance.gaps {
        return Err(
            "appearance.focus_ring_width cannot exceed appearance.gaps, which defaults to 0 - set gaps as well"
                .into(),
        );
    }
    at_most("appearance.blur_radius", raw.appearance.blur_radius, 64)?;
    if let Some(radius) = raw.appearance.window_blur_radius {
        at_most("appearance.window_blur_radius", radius, 64)?;
    }
    if let Some(radius) = raw.appearance.shell_blur_radius {
        at_most("appearance.shell_blur_radius", radius, 64)?;
    }
    at_most("appearance.corner_radius", raw.appearance.corner_radius, 64)?;
    at_most("appearance.shadow_radius", raw.appearance.shadow_radius, 64)?;
    finite_in(
        "appearance.shadow_opacity",
        raw.appearance.shadow_opacity,
        0.0..=1.0,
    )?;
    for (name, offset) in [
        ("shadow_offset_x", raw.appearance.shadow_offset_x),
        ("shadow_offset_y", raw.appearance.shadow_offset_y),
    ] {
        if !(-64..=64).contains(&offset) {
            return Err(format!("appearance.{name} must be between -64 and 64"));
        }
    }
    finite_in("appearance.opacity", raw.appearance.opacity, 0.1..=1.0)?;
    if !(16..=48).contains(&raw.appearance.titlebar_height) {
        return Err("appearance.titlebar_height must be between 16 and 48".into());
    }
    let titlebar_color = color_with_override(
        &raw.colors.titlebar,
        "colors.titlebar",
        &raw.appearance.titlebar_color,
        "appearance.titlebar_color",
    )?;
    at_most("animations.duration_ms", raw.animations.duration_ms, 5000)?;
    finite_in("animations.slowdown", raw.animations.slowdown, 0.1..=100.0)?;
    for (name, value) in [
        ("cursor_theme", &raw.theme.cursor_theme),
        ("icon_theme", &raw.theme.icon_theme),
        ("gtk_theme", &raw.theme.gtk_theme),
        ("qt_style", &raw.theme.qt_style),
        ("qt_platform_theme", &raw.theme.qt_platform_theme),
        ("font", &raw.theme.font),
        ("titlebar_font", &raw.theme.titlebar_font),
    ] {
        if value.as_ref().is_some_and(|value| value.trim().is_empty()) {
            return Err(format!("theme.{name} cannot be empty"));
        }
    }
    if raw
        .theme
        .cursor_size
        .is_some_and(|size| !(1..=256).contains(&size))
    {
        return Err("theme.cursor_size must be between 1 and 256".into());
    }
    let focus_ring_color = color_with_override(
        &raw.colors.focus_ring,
        "colors.focus_ring",
        &raw.appearance.focus_ring_color,
        "appearance.focus_ring_color",
    )?;
    let shadow_color = premultiply(
        color_with_override(
            &raw.colors.shadow,
            "colors.shadow",
            &raw.appearance.shadow_color,
            "appearance.shadow_color",
        )?,
        raw.appearance.shadow_opacity as f32,
    );
    finite_in("overview.zoom", raw.overview.zoom, OVERVIEW_ZOOM_RANGE)?;
    let backdrop_color = color_with_override(
        &raw.colors.backdrop,
        "colors.backdrop",
        &raw.overview.backdrop_color,
        "overview.backdrop_color",
    )?;
    if let Some(path) = &raw.backend.drm_device
        && !path.is_absolute()
    {
        return Err("backend.drm_device must be an absolute path".into());
    }
    if raw
        .backend
        .connector
        .as_ref()
        .is_some_and(|connector| connector.trim().is_empty())
    {
        return Err("backend.connector cannot be empty".into());
    }
    if raw
        .security
        .clipboard_clients
        .iter()
        .any(|name| name.trim().is_empty())
    {
        return Err("security.clipboard_clients entries cannot be empty".into());
    }
    if raw.security.privileged_clients.is_some() {
        tracing::warn!(
            "security.privileged_clients is no longer used and can be removed; \
             system-installed programs are trusted automatically, and clipboard \
             access is granted with security.clipboard_clients"
        );
    }
    for (index, command) in raw.autostart.commands.iter().enumerate() {
        executable(&format!("autostart.commands[{index}]"), command)?;
    }
    if raw.backend.connector.is_some() && !raw.monitors.is_empty() {
        return Err("backend.connector cannot be used with [[monitors]]".into());
    }

    let mut monitors = Vec::new();
    for monitor in raw.monitors {
        if monitor.connector.trim().is_empty() {
            return Err("monitors.connector cannot be empty".into());
        }
        if monitors
            .iter()
            .any(|item: &MonitorConfig| item.connector == monitor.connector)
        {
            return Err(format!(
                "duplicate monitor connector `{}`",
                monitor.connector
            ));
        }
        if monitor.focus_at_startup
            && monitors
                .iter()
                .any(|item: &MonitorConfig| item.focus_at_startup)
        {
            return Err("only one monitor can set focus_at_startup = true".into());
        }
        if monitor
            .resolution
            .is_some_and(|[width, height]| width == 0 || height == 0)
        {
            return Err(format!(
                "monitor `{}` resolution must be non-zero",
                monitor.connector
            ));
        }
        if monitor
            .refresh
            .is_some_and(|refresh| !refresh.is_finite() || refresh <= 0.0)
        {
            return Err(format!(
                "monitor `{}` refresh must be positive",
                monitor.connector
            ));
        }
        if !monitor.scale.is_finite() || monitor.scale <= 0.0 {
            return Err(format!(
                "monitor `{}` scale must be positive",
                monitor.connector
            ));
        }
        monitors.push(monitor);
    }

    let mut scratchpads = Vec::new();
    for (name, scratchpad) in raw.scratchpads {
        if name.trim().is_empty() {
            return Err("scratchpad names cannot be empty".into());
        }
        if name.starts_with(NUMBERED_SCRATCHPAD_PREFIX) {
            return Err(format!("scratchpad name `{name}` is reserved"));
        }
        executable(&format!("scratchpads.{name}.command"), &scratchpad.command)?;
        if scratchpad.app_id.trim().is_empty() {
            return Err(format!("scratchpads.{name}.app_id cannot be empty"));
        }
        if scratchpads
            .iter()
            .any(|item: &ScratchpadConfig| item.app_id == scratchpad.app_id)
        {
            return Err(format!(
                "scratchpad app_id `{}` is configured more than once",
                scratchpad.app_id
            ));
        }
        if scratchpad
            .size
            .iter()
            .any(|value| !value.is_finite() || !(1.0..=100.0).contains(value))
        {
            return Err(format!(
                "scratchpads.{name}.size values must be between 1 and 100"
            ));
        }
        if let Some(position) = scratchpad.position
            && (position
                .iter()
                .any(|value| !value.is_finite() || !(0.0..=100.0).contains(value))
                || position[0] + scratchpad.size[0] > 100.0
                || position[1] + scratchpad.size[1] > 100.0)
        {
            return Err(format!(
                "scratchpads.{name}.position and size must fit within 100 percent"
            ));
        }
        at_most(
            &format!("scratchpads.{name}.margin"),
            scratchpad.margin,
            256,
        )?;
        scratchpads.push(ScratchpadConfig {
            name,
            command: scratchpad.command,
            app_id: scratchpad.app_id,
            edge: scratchpad.edge,
            size: scratchpad.size,
            position: scratchpad.position,
            margin: scratchpad.margin.into(),
        });
    }

    let mut bindings = Vec::new();
    let workspace = raw.bindings.workspace;
    let numbered_scratchpads = raw.bindings.numbered_scratchpads;
    let command_bindings = raw.bindings.commands;
    let scratchpad_bindings = raw.bindings.scratchpads;
    if workspace.switch.len() != 9 || workspace.r#move.len() != 9 {
        return Err("bindings.workspace switch and move must each contain exactly 9 lists".into());
    }
    if numbered_scratchpads.toggle.len() != 9 || numbered_scratchpads.assign.len() != 9 {
        return Err(
            "bindings.numbered_scratchpads toggle and assign must each contain exactly 9 lists"
                .into(),
        );
    }
    if let Some(unknown) = raw
        .bindings
        .actions
        .keys()
        .find(|name| !DEFAULT_BINDINGS.iter().any(|(known, _, _)| known == name))
    {
        return Err(format!("unknown binding action `{unknown}`"));
    }
    for (name, action, defaults) in DEFAULT_BINDINGS {
        match raw.bindings.actions.get(*name) {
            Some(values) => {
                for value in values {
                    add_binding(&mut bindings, value, *action)?;
                }
            }
            None => {
                for value in *defaults {
                    add_binding(&mut bindings, value, *action)?;
                }
            }
        }
    }

    let mut bind_list = |values: &[String], action: Action| -> Result<(), String> {
        for value in values {
            add_binding(&mut bindings, value, action)?;
        }
        Ok(())
    };
    bind_list(&workspace.previous, Action::PreviousWorkspace)?;
    bind_list(&workspace.next, Action::NextWorkspace)?;
    bind_list(&workspace.move_previous, Action::MoveToPreviousWorkspace)?;
    bind_list(&workspace.move_next, Action::MoveToNextWorkspace)?;
    for (index, values) in workspace.switch.iter().enumerate() {
        bind_list(values, Action::SwitchWorkspace(index))?;
    }
    for (index, values) in workspace.r#move.iter().enumerate() {
        bind_list(values, Action::MoveToWorkspace(index))?;
    }
    for (index, values) in numbered_scratchpads.toggle.iter().enumerate() {
        bind_list(values, Action::ToggleNumberedScratchpad(index))?;
    }
    for (index, values) in numbered_scratchpads.assign.iter().enumerate() {
        bind_list(values, Action::AssignNumberedScratchpad(index))?;
    }
    let mut binding_commands = Vec::new();
    for (value, command) in command_bindings {
        executable(&format!("bindings.commands.{value}"), &command)?;
        let action = Action::LaunchCommand(binding_commands.len());
        add_binding(&mut bindings, &value, action)?;
        binding_commands.push(command);
    }
    for (value, name) in scratchpad_bindings {
        let Some(index) = scratchpads
            .iter()
            .position(|scratchpad| scratchpad.name == name)
        else {
            return Err(format!(
                "bindings.scratchpads.{value} names unknown scratchpad `{name}`"
            ));
        };
        add_binding(&mut bindings, &value, Action::ToggleScratchpad(index))?;
    }

    Ok(Config {
        layout,
        appearance: AppearanceConfig {
            gaps: raw.appearance.gaps.into(),
            smart_gaps: raw.appearance.smart_gaps,
            focus_ring_width: raw.appearance.focus_ring_width.into(),
            focus_ring_color,
            corner_radius: raw.appearance.corner_radius.into(),
            shadow: raw.appearance.shadow,
            shadow_radius: raw.appearance.shadow_radius.into(),
            shadow_color,
            shadow_offset_x: raw.appearance.shadow_offset_x.into(),
            shadow_offset_y: raw.appearance.shadow_offset_y.into(),
            overview_shadows: raw.appearance.overview_shadows,
            blur: raw.appearance.blur,
            blur_radius: raw.appearance.blur_radius.into(),
            window_blur: raw.appearance.window_blur,
            window_blur_radius: raw.appearance.window_blur_radius.map(Into::into),
            shell_blur: raw.appearance.shell_blur,
            shell_blur_radius: raw.appearance.shell_blur_radius.map(Into::into),
            transparency: raw.appearance.transparency,
            opacity: raw.appearance.opacity as f32,
            titlebars: raw.appearance.titlebars,
            titlebar_height: raw.appearance.titlebar_height.into(),
            titlebar_color,
        },
        animations: AnimationConfig {
            enabled: raw.animations.enabled,
            duration: Duration::from_secs_f64(
                f64::from(raw.animations.duration_ms) / 1000.0 * raw.animations.slowdown,
            ),
        },
        overview: OverviewConfig {
            zoom: raw.overview.zoom,
            backdrop_color,
            scratchpad_position: raw.overview.scratchpad_position,
        },
        input: raw.input,
        theme: raw.theme,
        backend: raw.backend,
        security: SecurityConfig {
            clipboard_clients: raw.security.clipboard_clients,
        },
        monitors,
        autostart: raw.autostart.commands,
        scratchpads,
        binding_commands,
        bindings,
    })
}

fn add_binding(
    bindings: &mut Vec<(Binding, Action)>,
    value: &str,
    action: Action,
) -> Result<(), String> {
    let binding = Binding::parse(value)?;
    match (binding.trigger, action) {
        (BindingTrigger::Button(_), Action::TabGroupDrag) => {}
        (BindingTrigger::Button(_), _) => {
            return Err(format!(
                "binding `{value}` uses a mouse button for a non-drag action"
            ));
        }
        (_, Action::TabGroupDrag) => {
            return Err(format!(
                "binding `{value}` for tab_group_drag must use a mouse button"
            ));
        }
        _ => {}
    }
    if let Some((_, existing_action)) = bindings.iter().find(|(item, _)| *item == binding) {
        if *existing_action != action {
            return Err(format!(
                "binding `{value}` is assigned to more than one action"
            ));
        }
    } else {
        bindings.push((binding, action));
    }
    Ok(())
}

/// Below this the previews stop being readable; above it the strip stops
/// showing more than one workspace, which is the whole point of the overview.
const OVERVIEW_ZOOM_RANGE: std::ops::RangeInclusive<f64> = 0.2..=0.75;

fn parse_color(value: &str, field: &str) -> Result<[f32; 4], String> {
    let complain = || format!("{field} must use #RRGGBB");
    let hex = value
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6)
        .ok_or_else(complain)?;
    let color = u32::from_str_radix(hex, 16).map_err(|_| complain())?;
    Ok([
        ((color >> 16) & 0xff) as f32 / 255.0,
        ((color >> 8) & 0xff) as f32 / 255.0,
        (color & 0xff) as f32 / 255.0,
        1.0,
    ])
}

/// Fold an alpha into an opaque colour. Render blending expects premultiplied
/// components, so a half-transparent red is `[0.5, 0.0, 0.0, 0.5]`.
fn premultiply(color: [f32; 4], alpha: f32) -> [f32; 4] {
    [color[0] * alpha, color[1] * alpha, color[2] * alpha, alpha]
}

fn parse_transform(value: &str) -> Result<Transform, String> {
    if value.eq_ignore_ascii_case("normal") {
        Ok(Transform::Normal)
    } else if value == "90" {
        Ok(Transform::_90)
    } else if value == "180" {
        Ok(Transform::_180)
    } else if value == "270" {
        Ok(Transform::_270)
    } else if value.eq_ignore_ascii_case("flipped") {
        Ok(Transform::Flipped)
    } else if value.eq_ignore_ascii_case("flipped-90") {
        Ok(Transform::Flipped90)
    } else if value.eq_ignore_ascii_case("flipped-180") {
        Ok(Transform::Flipped180)
    } else if value.eq_ignore_ascii_case("flipped-270") {
        Ok(Transform::Flipped270)
    } else {
        Err(format!("unknown monitor transform `{value}`"))
    }
}

fn invalid_data(path: &Path, message: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {message}", path.display()),
    )
}

/// The shipped clipboard allowlist, verbatim, for the tests that swap it out.
#[cfg(test)]
const CLIPBOARD: &str = "clipboard_clients = []\n";

/// The annotated reference at the repo root. It names every option, so the
/// tests use it as the document to mutate one value in - and compiling it here
/// means a typo in the reference fails the test run.
#[cfg(test)]
const EXAMPLE_CONFIG: &str = include_str!("../EXAMPLE.toml");

/// Appended to `EXAMPLE_CONFIG` by the tests that need configured monitors.
#[cfg(test)]
const MONITORS: &str = r#"
[[monitors]]
connector = "DP-2"
# focus_at_startup = true
resolution = [2560, 1440]
refresh = 120.0
position = [0, 0]
scale = 1.0
transform = "normal"
vrr = "automatic"

[[monitors]]
connector = "DP-1"
resolution = [2560, 1440]
refresh = 199.999
position = [2560, 0]
scale = 1.0
transform = "normal"
vrr = "automatic"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Drops one TOML section, header and all, up to the next section header.
    /// `str::replace`, but it refuses to do nothing.
    ///
    /// The fixtures below are built by rewriting literal lines of
    /// `EXAMPLE.toml`. `str::replace` returns its input unchanged when the
    /// needle is absent, so rewording one of those lines would quietly turn the
    /// assertion that follows into one that tests nothing - the hazard
    /// REFERENCE.md warns about. This fails loudly instead.
    trait Edited {
        fn edited(&self, from: &str, to: &str) -> String;
    }

    impl Edited for str {
        #[track_caller]
        fn edited(&self, from: &str, to: &str) -> String {
            assert!(
                self.contains(from),
                "the fixture no longer contains `{from}`"
            );
            self.replace(from, to)
        }
    }

    /// What `config` does when the chord `keys` is pressed - spelled exactly as
    /// a user would spell it in TOML.
    ///
    /// `Binding::parse` is the same parser the config itself uses, so this
    /// cannot drift from what a real binding means, and it turns ten lines of
    /// `ModifiersState { .. }` plus `keysym_from_name` into one string.
    fn pressed(config: &Config, keys: &str) -> Option<Action> {
        let binding = Binding::parse(keys).unwrap_or_else(|error| panic!("{keys}: {error}"));
        let modifiers = ModifiersState {
            ctrl: binding.ctrl,
            alt: binding.alt,
            shift: binding.shift,
            logo: binding.logo,
            ..Default::default()
        };
        match binding.trigger {
            BindingTrigger::Key(keysym) => config.action(&modifiers, keysym),
            BindingTrigger::Wheel(direction) => config.wheel_action(&modifiers, direction),
            BindingTrigger::Button(button) => config
                .tab_group_drag(&modifiers, button)
                .then_some(Action::TabGroupDrag),
        }
    }

    fn without_section(source: &str, header: &str) -> String {
        let start = source.find(header).expect("section not found");
        let body = start + header.len();
        let end = source[body..]
            .find("\n[")
            .map_or(source.len(), |offset| body + offset + 1);
        format!("{}{}", &source[..start], &source[end..])
    }

    /// `EXAMPLE.toml` is the reference every option is documented in, so what it
    /// parses to is the contract. Note that the *defaults* are the off state in
    /// `Default` and `FALLBACK_CONFIG`, not these values.
    #[test]
    fn layout_options_parse_validate_and_migrate() {
        let config = parse(EXAMPLE_CONFIG).unwrap();
        assert_eq!(config.layout.default, LayoutMode::Scrolling);
        assert_eq!(config.layout.master_stack, MasterStackConfig::default());
        assert_eq!(config.layout.dwindle, DwindleConfig::default());
        assert!(config.layout.monocle.gaps);

        let edited = EXAMPLE_CONFIG
            .edited(r#"position = "left""#, r#"position = "bottom""#)
            .edited(r#"split = "alternate""#, r#"split = "longest""#)
            .edited(r#"default = "scrolling""#, r#"default = "dwindle""#);
        let config = parse(&edited).unwrap();
        assert_eq!(config.layout.master_stack.position, MasterPosition::Bottom);
        assert_eq!(config.layout.dwindle.split, DwindleSplit::Longest);
        assert_eq!(config.layout.default, LayoutMode::Dwindle);

        for (from, to, field) in [
            ("master_ratio = 0.6", "master_ratio = 0.95", "master_ratio"),
            ("master_count = 1", "master_count = 0", "master_count"),
            ("split_ratio = 0.5", "split_ratio = 0.0", "split_ratio"),
            (
                r#"enabled_layouts = ["scrolling", "dwindle", "master_stack", "monocle"]"#,
                r#"enabled_layouts = ["dwindle"]"#,
                "layout.default",
            ),
        ] {
            let error = parse(&EXAMPLE_CONFIG.edited(from, to)).unwrap_err();
            assert!(error.contains(field), "{error}");
        }

        // Unset, the default is the first layout in the cycle.
        let config = parse(
            &EXAMPLE_CONFIG
                .edited(r#"default = "scrolling""#, "")
                .edited(
                    r#"enabled_layouts = ["scrolling", "dwindle", "master_stack", "monocle"]"#,
                    r#"enabled_layouts = ["monocle", "dwindle"]"#,
                ),
        )
        .unwrap();
        assert_eq!(config.layout.default, LayoutMode::Monocle);

        // The scrolling keys still work in their old place; the new one wins.
        let legacy = parse("[layout]\ncolumn_width = 0.4\ncenter_focused_column = true\n").unwrap();
        assert_eq!(legacy.layout.scrolling.column_width, 0.4);
        assert!(legacy.layout.scrolling.center_focused_column);
        let both = parse("[layout]\ncolumn_width = 0.4\n[layout.scrolling]\ncolumn_width = 0.8\n")
            .unwrap();
        assert_eq!(both.layout.scrolling.column_width, 0.8);
    }

    #[test]
    fn colors_section_overrides_the_look_sections() {
        let config = parse(&format!(
            "{}\n[colors]\nfocus_ring = \"#ff0000\"\nbackdrop = \"#00ff00\"\n",
            EXAMPLE_CONFIG
        ))
        .unwrap();
        assert_eq!(config.appearance.focus_ring_color, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(config.overview.backdrop_color, [0.0, 1.0, 0.0, 1.0]);
        // Unset keys keep the section's own colour.
        assert_eq!(
            config.appearance.titlebar_color,
            [31.0 / 255.0, 31.0 / 255.0, 36.0 / 255.0, 1.0]
        );
        let error = parse(&format!(
            "{}\n[colors]\nshadow = \"black\"\n",
            EXAMPLE_CONFIG
        ))
        .unwrap_err();
        assert!(error.contains("colors.shadow"), "{error}");
    }

    #[test]
    fn the_reference_config_parses_to_its_documented_values() {
        let config = parse(EXAMPLE_CONFIG).unwrap();
        assert_eq!(config.bindings.len(), 91);
        assert_eq!(
            pressed(&config, "Super+minus"),
            Some(Action::DecreaseMasterCount)
        );
        assert_eq!(
            pressed(&config, "Super+equal"),
            Some(Action::IncreaseMasterCount)
        );
        assert_eq!(
            pressed(&config, "Super+Alt+1"),
            Some(Action::ToggleNumberedScratchpad(0))
        );
        assert_eq!(
            pressed(&config, "Super+Alt+Shift+1"),
            Some(Action::AssignNumberedScratchpad(0))
        );
        assert!(!config.layout.tab_grouping);
        assert_eq!(pressed(&config, "Super+Shift+bracketleft"), None);
        assert!(!(pressed(&config, "Super+Ctrl+MouseLeft") == Some(Action::TabGroupDrag)));
        let enabled =
            parse(&EXAMPLE_CONFIG.edited("tab_grouping = false", "tab_grouping = true")).unwrap();
        assert_eq!(
            pressed(&enabled, "Super+Shift+bracketleft"),
            Some(Action::TabGroupLeft)
        );
        assert!((pressed(&enabled, "Super+Ctrl+MouseLeft") == Some(Action::TabGroupDrag)));
        assert!(
            parse(&EXAMPLE_CONFIG.edited(
                "tab_group_drag = [\"Super+Ctrl+MouseLeft\"]",
                "tab_group_drag = [\"Super+Ctrl+x\"]",
            ))
            .unwrap_err()
            .contains("must use a mouse button")
        );
        assert!(
            parse(&EXAMPLE_CONFIG.edited(
                "focus_left = [\"Super+h\", \"Super+Left\"]",
                "focus_left = [\"Super+MouseRight\"]",
            ))
            .unwrap_err()
            .contains("non-drag action")
        );
        assert_eq!(
            pressed(&config, "Super+Shift+space"),
            Some(Action::ToggleFloating)
        );
        assert_eq!(pressed(&config, "Super+o"), Some(Action::ToggleOverview));
        let disabled = parse(&EXAMPLE_CONFIG.edited(
            "toggle_floating = [\"Super+Shift+space\"]",
            "toggle_floating = []",
        ))
        .unwrap();
        assert_eq!(pressed(&disabled, "Super+Shift+space"), None);
        assert_eq!(
            pressed(&config, "Super+Ctrl+k"),
            Some(Action::DecreaseRowHeight)
        );
        assert_eq!(
            pressed(&config, "Super+Ctrl+Down"),
            Some(Action::IncreaseRowHeight)
        );
        assert!(!config.input.focus_follows_mouse);
        assert!(config.input.middle_click_paste);
        assert_eq!(config.theme, ThemeConfig::default());
        assert_eq!(config.layout.scrolling.column_width, 0.6);
        assert_eq!(config.layout.enabled_layouts, default_enabled_layouts());
        assert_eq!(
            config.layout.scrolling.preset_column_widths,
            [0.33333, 0.5, 0.66667]
        );
        assert_eq!(pressed(&config, "Super+Tab"), Some(Action::CycleLayout));
        assert_eq!(config.appearance.gaps, 15);
        assert_eq!(config.appearance.focus_ring_width, 1);
        assert_eq!(
            config.appearance.focus_ring_color,
            [11.0 / 255.0, 61.0 / 255.0, 145.0 / 255.0, 1.0]
        );
        assert_eq!(config.appearance.blur_radius, 8);
        assert_eq!(config.appearance.corner_radius, 8);
        assert_eq!(config.appearance.shadow_radius, 12);
        assert_eq!(config.appearance.shadow_offset_y, 4);
        // Black at 45%: premultiplied, so only the alpha carries the opacity.
        assert_eq!(config.appearance.shadow_color, [0.0, 0.0, 0.0, 0.45]);
        assert!(config.appearance.shadow_enabled());
        assert!(config.appearance.blur_enabled());
        assert_eq!(config.appearance.window_opacity(), 0.95);
        assert!(config.appearance.titlebars);
        assert_eq!(config.appearance.titlebar_height, 24);
        assert_eq!(
            config.appearance.titlebar_color,
            [31.0 / 255.0, 31.0 / 255.0, 36.0 / 255.0, 1.0]
        );
        assert!(config.animations.active());
        assert_eq!(config.overview.zoom, 0.5);
        assert_eq!(
            config.overview.backdrop_color,
            [28.0 / 255.0, 28.0 / 255.0, 28.0 / 255.0, 1.0]
        );
        assert!(
            parse(&EXAMPLE_CONFIG.edited("zoom = 0.5", "zoom = 0.9"))
                .unwrap_err()
                .contains("overview.zoom must be between")
        );
        assert!(
            parse(&EXAMPLE_CONFIG.edited(
                r##"backdrop_color = "#1c1c1c""##,
                r#"backdrop_color = "grey""#
            ))
            .unwrap_err()
            .contains("overview.backdrop_color must use #RRGGBB")
        );
        assert_eq!(
            config.overview.scratchpad_position,
            ScratchpadOverviewPosition::Centered
        );
        let left = parse(&EXAMPLE_CONFIG.edited(
            "scratchpad_position = \"centered\"",
            "scratchpad_position = \"left\"",
        ))
        .unwrap();
        assert_eq!(
            left.overview.scratchpad_position,
            ScratchpadOverviewPosition::Left
        );

        // A config written before the overview existed still gets its defaults.
        let legacy_overview = parse(
            &EXAMPLE_CONFIG
                .edited("zoom = 0.5\n", "")
                .edited(r##"backdrop_color = "#1c1c1c""##, ""),
        )
        .unwrap();
        assert_eq!(legacy_overview.overview, config.overview);
        assert!(config.backend.direct_scanout);
        // The shipped config and the built-in default must not drift apart.
        assert_eq!(config.security, SecurityConfig::default());
        // No clipboard tool here on purpose: ext-data-control-v1 sees every copy.
        assert!(config.security.clipboard_clients.is_empty());
        assert!(
            parse(&EXAMPLE_CONFIG.edited(CLIPBOARD, "clipboard_clients = [\"  \"]\n"))
                .unwrap_err()
                .contains("cannot be empty")
        );
        // An older config naming the retired key still loads.
        let legacy = EXAMPLE_CONFIG.edited(
            CLIPBOARD,
            "clipboard_clients = []\nprivileged_clients = [\"xdg-desktop-portal\"]\n",
        );
        assert_eq!(parse(&legacy).unwrap().security, SecurityConfig::default());
        assert_eq!(config.animations.duration, Duration::from_millis(150));
        // The shipped config configures no monitors; they are auto-detected.
        assert!(config.monitors.is_empty());
        assert_eq!(config.startup_monitor(), None);
        assert!(config.autostart.is_empty());

        let with_monitors = format!("{EXAMPLE_CONFIG}{MONITORS}");
        let monitored = parse(&with_monitors).unwrap();
        assert_eq!(monitored.monitors.len(), 2);
        assert_eq!(monitored.monitors[0].connector, "DP-2");
        assert!(!monitored.monitors[0].focus_at_startup);
        assert_eq!(monitored.startup_monitor(), None);
        assert_eq!(monitored.monitors[0].vrr, VrrPolicy::Automatic);
        assert_eq!(monitored.monitors[0].scale, 1.0);
        assert_eq!(monitored.monitors[1].transform, Transform::Normal);
        let default_scale = parse(&format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS.edited("scale = 1.0\n", "")
        ))
        .unwrap();
        assert_eq!(default_scale.monitors[0].scale, 1.0);
        assert_eq!(pressed(&config, "Super+Shift+k"), Some(Action::SwapUp));
        assert_eq!(
            pressed(&config, "Super+comma"),
            Some(Action::FocusMonitorLeft)
        );
        assert_eq!(pressed(&config, "Super+WheelScrollUp"), None);
    }

    /// A bad value must cost the user that value's error message, never the
    /// session - and must say which key it was.
    #[test]
    fn out_of_range_values_are_rejected_and_name_their_key() {
        let invalid_width = EXAMPLE_CONFIG.edited("column_width = 0.6", "column_width = 2.0");
        assert!(
            parse(&invalid_width)
                .unwrap_err()
                .contains("between 0.1 and 1.0")
        );

        let no_layouts = EXAMPLE_CONFIG.edited(
            "enabled_layouts = [\"scrolling\", \"dwindle\", \"master_stack\", \"monocle\"]",
            "enabled_layouts = []",
        );
        assert!(
            parse(&no_layouts)
                .unwrap_err()
                .contains("must not be empty")
        );
        let duplicate_layout = EXAMPLE_CONFIG.edited(
            "enabled_layouts = [\"scrolling\", \"dwindle\", \"master_stack\", \"monocle\"]",
            "enabled_layouts = [\"scrolling\", \"scrolling\"]",
        );
        assert!(parse(&duplicate_layout).unwrap_err().contains("duplicates"));
        let unknown_layout = EXAMPLE_CONFIG.edited("\"dwindle\"", "\"grid\"");
        assert!(
            parse(&unknown_layout)
                .unwrap_err()
                .contains("unknown variant")
        );

        let invalid_presets = EXAMPLE_CONFIG.edited(
            "preset_column_widths = [0.33333, 0.5, 0.66667]",
            "preset_column_widths = []",
        );
        assert!(
            parse(&invalid_presets)
                .unwrap_err()
                .contains("preset_column_widths")
        );

        let invalid_color = EXAMPLE_CONFIG.edited("#0b3d91", "blue");
        assert!(parse(&invalid_color).unwrap_err().contains("#RRGGBB"));

        let invalid_ring = EXAMPLE_CONFIG.edited("focus_ring_width = 1", "focus_ring_width = 16");
        assert!(parse(&invalid_ring).unwrap_err().contains("cannot exceed"));

        let invalid_corner = EXAMPLE_CONFIG.edited("corner_radius = 8", "corner_radius = 65");
        assert!(
            parse(&invalid_corner)
                .unwrap_err()
                .contains("corner_radius")
        );

        let invalid_titlebar =
            EXAMPLE_CONFIG.edited("titlebar_height = 24", "titlebar_height = 12");
        assert!(
            parse(&invalid_titlebar)
                .unwrap_err()
                .contains("titlebar_height")
        );
        let invalid_titlebar_color =
            EXAMPLE_CONFIG.edited("titlebar_color = \"#1f1f24\"", "titlebar_color = \"grey\"");
        assert!(
            parse(&invalid_titlebar_color)
                .unwrap_err()
                .contains("appearance.titlebar_color")
        );

        let invalid_shadow = EXAMPLE_CONFIG.edited("shadow_radius = 12", "shadow_radius = 65");
        assert!(
            parse(&invalid_shadow)
                .unwrap_err()
                .contains("shadow_radius")
        );

        let invalid_offset = EXAMPLE_CONFIG.edited("shadow_offset_y = 4", "shadow_offset_y = -65");
        assert!(
            parse(&invalid_offset)
                .unwrap_err()
                .contains("shadow_offset_y")
        );

        // The colour error has to name the key that is wrong, not the first key
        // that happens to be a colour.
        let invalid_shadow_color =
            EXAMPLE_CONFIG.edited(r##"shadow_color = "#000000""##, r#"shadow_color = "black""#);
        assert!(
            parse(&invalid_shadow_color)
                .unwrap_err()
                .contains("shadow_color")
        );

        let invalid_opacity = EXAMPLE_CONFIG.edited("opacity = 0.95", "opacity = 1.5");
        assert!(parse(&invalid_opacity).unwrap_err().contains("opacity"));

        let invalid_duration = EXAMPLE_CONFIG.edited("duration_ms = 150", "duration_ms = 5001");
        assert!(
            parse(&invalid_duration)
                .unwrap_err()
                .contains("duration_ms")
        );

        let invalid_slowdown = EXAMPLE_CONFIG.edited("slowdown = 1.0", "slowdown = 0.0");
        assert!(parse(&invalid_slowdown).unwrap_err().contains("slowdown"));

        // slowdown scales duration; the renderer only ever sees the product.
        let slowed = EXAMPLE_CONFIG.edited("slowdown = 1.0", "slowdown = 3.0");
        assert_eq!(
            parse(&slowed).unwrap().animations.duration,
            Duration::from_millis(450)
        );

        // Both switches independently disable their effect.
        let no_blur = EXAMPLE_CONFIG.edited("blur = true", "blur = false");
        assert!(!parse(&no_blur).unwrap().appearance.blur_enabled());
        let window_blur_only = parse(&EXAMPLE_CONFIG.edited(
            "blur = true",
            "blur = false\nwindow_blur = true\nwindow_blur_radius = 10\nshell_blur = false",
        ))
        .unwrap();
        assert!(window_blur_only.appearance.window_blur_enabled());
        assert_eq!(window_blur_only.appearance.effective_window_blur_radius(), 10);
        assert!(!window_blur_only.appearance.shell_blur_enabled());
        assert!(window_blur_only.appearance.blur_enabled());

        let explicit_shadow_on = parse("[appearance]\nshadow = true\nshadow_radius = 0\n").unwrap();
        assert!(explicit_shadow_on.appearance.shadow_enabled());
        assert_eq!(
            explicit_shadow_on.appearance.effective_shadow_radius(),
            AppearanceConfig::DEFAULT_SHADOW_RADIUS
        );
        let explicit_shadow_off =
            parse(&EXAMPLE_CONFIG.edited("shadow_radius = 12", "shadow_radius = 12\nshadow = false"))
                .unwrap();
        assert!(!explicit_shadow_off.appearance.shadow_enabled());
        assert_eq!(explicit_shadow_off.appearance.effective_shadow_radius(), 0);
        let opaque = EXAMPLE_CONFIG.edited("transparency = true", "transparency = false");
        assert_eq!(parse(&opaque).unwrap().appearance.window_opacity(), 1.0);
        let no_scanout =
            parse(&EXAMPLE_CONFIG.edited("direct_scanout = true", "direct_scanout = false"))
                .unwrap();
        assert!(!no_scanout.backend.direct_scanout);
        let mut active = parse(EXAMPLE_CONFIG).unwrap();
        assert!(active.apply_runtime(no_scanout));
        assert!(active.backend.direct_scanout);
        let no_animation = EXAMPLE_CONFIG.edited("enabled = true", "enabled = false");
        assert!(!parse(&no_animation).unwrap().animations.active());

        let themed = parse(&format!(
            "{EXAMPLE_CONFIG}\n[theme]\ncursor_theme = \"Oxygen_Zion\"\ncursor_size = 24\nicon_theme = \"Papirus-Dark\"\ngtk_theme = \"Breeze\"\nqt_style = \"Breeze\"\nfont = \"Sans 11\"\n"
        ))
        .unwrap();
        assert_eq!(themed.theme.cursor_size, Some(24));
        assert_eq!(themed.theme.qt_style.as_deref(), Some("Breeze"));
        assert!(
            parse(&format!("{EXAMPLE_CONFIG}\n[theme]\ncursor_size = 0\n"))
                .unwrap_err()
                .contains("between 1 and 256")
        );
        assert!(
            parse(&format!("{EXAMPLE_CONFIG}\n[theme]\nfont = \" \"\n"))
                .unwrap_err()
                .contains("cannot be empty")
        );
    }

    /// Ambiguous chords, unknown actions, unknown keys and wheel bindings.
    #[test]
    fn bindings_reject_what_they_cannot_mean() {
        let ambiguous = EXAMPLE_CONFIG.edited(
            "focus_right = [\"Super+l\", \"Super+Right\"]",
            "focus_right = [\"Super+h\"]",
        );
        assert!(
            parse(&ambiguous)
                .unwrap_err()
                .contains("more than one action")
        );

        let unknown_action = EXAMPLE_CONFIG.edited("focus_left = ", "focus_lft = ");
        assert!(
            parse(&unknown_action)
                .unwrap_err()
                .contains("unknown binding action")
        );

        let invalid_binding = EXAMPLE_CONFIG.edited("Super+h", "Hyper+h");
        assert!(
            parse(&invalid_binding)
                .unwrap_err()
                .contains("unknown modifier")
        );

        let wheel_bindings = EXAMPLE_CONFIG
            .edited(
                "focus_left = [\"Super+h\", \"Super+Left\"]",
                "focus_left = [\"Super+h\", \"Super+Left\", \"Super+WheelScrollUp\"]",
            )
            .edited(
                "decrease_column_width = [\"Super+Ctrl+h\", \"Super+Ctrl+Left\"]",
                "decrease_column_width = [\"Ctrl+Alt+WheelScrollDown\"]",
            )
            .edited(
                "increase_column_width = [\"Super+Ctrl+l\", \"Super+Ctrl+Right\"]",
                "increase_column_width = [\"Ctrl+Alt+WheelScrollUp\"]",
            );
        let config = parse(&wheel_bindings).unwrap();
        assert_eq!(
            pressed(&config, "Super+WheelScrollUp"),
            Some(Action::FocusLeft)
        );
        assert_eq!(
            pressed(&config, "Ctrl+Alt+WheelScrollDown"),
            Some(Action::DecreaseColumnWidth)
        );
        let duplicate_wheel = wheel_bindings.edited(
            "increase_column_width = [\"Ctrl+Alt+WheelScrollUp\"]",
            "increase_column_width = [\"Ctrl+Alt+WheelScrollDown\"]",
        );
        assert!(
            parse(&duplicate_wheel)
                .unwrap_err()
                .contains("more than one action")
        );
        assert!(
            parse(&wheel_bindings.edited("WheelScrollUp", "WheelScrollSideways"))
                .unwrap_err()
                .contains("unknown key")
        );

        let invalid_transform = format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS.replacen("transform = \"normal\"", "transform = \"sideways\"", 1)
        );
        assert!(
            parse(&invalid_transform)
                .unwrap_err()
                .contains("unknown monitor transform")
        );
        for scale in ["0.0", "nan"] {
            let invalid_scale = format!(
                "{EXAMPLE_CONFIG}{}",
                MONITORS.replacen("scale = 1.0", &format!("scale = {scale}"), 1)
            );
            assert!(
                parse(&invalid_scale)
                    .unwrap_err()
                    .contains("scale must be positive")
            );
        }

        let duplicate = format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS.edited("connector = \"DP-1\"", "connector = \"DP-2\"")
        );
        assert!(
            parse(&duplicate)
                .unwrap_err()
                .contains("duplicate monitor connector")
        );

        let startup_monitor = format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS.edited("# focus_at_startup = true", "focus_at_startup = true")
        );
        assert_eq!(
            parse(&startup_monitor).unwrap().startup_monitor(),
            Some("DP-2")
        );
        let duplicate_startup = startup_monitor.edited(
            "connector = \"DP-1\"\nresolution",
            "connector = \"DP-1\"\nfocus_at_startup = true\nresolution",
        );
        assert!(
            parse(&duplicate_startup)
                .unwrap_err()
                .contains("only one monitor")
        );
    }

    /// An option a user's config has never heard of falls back to the compiled
    /// default - which is the *off* state, not `EXAMPLE.toml`'s value.
    #[test]
    fn a_config_predating_a_section_gets_the_compiled_defaults() {
        let config = parse(EXAMPLE_CONFIG).unwrap();
        // A config predating every optional section falls back to the compiled
        // defaults, which are the off state - not to the reference's values.
        let legacy = without_section(EXAMPLE_CONFIG, "[appearance]");
        let legacy = without_section(&legacy, "[animations]");
        let legacy = without_section(&legacy, "[input]");
        let legacy = without_section(&legacy, "[security]");
        let legacy = without_section(&legacy, "[backend]")
            .edited("close_window = [\"Super+q\", \"Super+BackSpace\"]\n", "")
            .edited("toggle_fullscreen = [\"Super+Shift+f\"]\n", "")
            .edited("focus_monitor_left = [\"Super+comma\"]\n", "")
            .edited("quit = [\"Super+Shift+Escape\"]\n", "");
        let legacy = parse(&legacy).unwrap();
        // `close_window` and `quit` are in the fallback set, so dropping them
        // hands them back. `toggle_fullscreen` and `focus_monitor_left` are
        // not, so dropping them leaves them unbound: 91 - 2.
        assert_eq!(legacy.bindings.len(), 89);
        // Whole-struct comparison: the built-in defaults and FALLBACK_CONFIG
        // must not drift apart.
        let fallback = parse(FALLBACK_CONFIG).unwrap();
        assert_eq!(legacy.appearance, fallback.appearance);
        assert_eq!(legacy.animations, fallback.animations);
        assert_eq!(legacy.input, fallback.input);
        assert_eq!(legacy.backend, config.backend);
        assert_eq!(legacy.security, config.security);
        assert!(legacy.monitors.is_empty());
        let logo = ModifiersState {
            logo: true,
            ..Default::default()
        };
        assert_eq!(
            legacy.action(
                &logo,
                xkb::keysym_from_name("q", xkb::KEYSYM_CASE_INSENSITIVE)
            ),
            Some(Action::CloseWindow)
        );
        assert_eq!(
            legacy.action(
                &logo,
                xkb::keysym_from_name("comma", xkb::KEYSYM_CASE_INSENSITIVE)
            ),
            None
        );

        let pre_workspace_config = r#"
[layout]
column_width = 0.6
center_focused_column = false

[bindings]
focus_left = ["Super+h"]
focus_right = ["Super+l"]
swap_left = ["Super+Shift+h"]
swap_right = ["Super+Shift+l"]
"#;
        let config = parse(pre_workspace_config).unwrap();
        assert!(config.input.middle_click_paste);
        // The four it names, the fallback keys for the actions it does not
        // (focus/swap up and down, close, quit), the nine workspace switch and
        // nine move slots, and the fallback terminal.
        assert_eq!(config.bindings.len(), 4 + 11 + 18 + 1);

        let old_monitor_bindings = EXAMPLE_CONFIG
            .edited(
                "decrease_row_height = [\"Super+Ctrl+k\", \"Super+Ctrl+Up\"]\n",
                "",
            )
            .edited(
                "increase_row_height = [\"Super+Ctrl+j\", \"Super+Ctrl+Down\"]\n",
                "",
            )
            .edited(
                "focus_monitor_up = []",
                "focus_monitor_up = [\"Super+Ctrl+Up\"]",
            )
            .edited(
                "focus_monitor_down = []",
                "focus_monitor_down = [\"Super+Ctrl+Down\"]",
            );
        assert!(parse(&old_monitor_bindings).is_ok());

        let invalid_workspaces = EXAMPLE_CONFIG.edited(
            "  [\"Super+7\"], [\"Super+8\"], [\"Super+9\"],\n]",
            "  [\"Super+7\"], [\"Super+8\"],\n]",
        );
        assert!(
            parse(&invalid_workspaces)
                .unwrap_err()
                .contains("exactly 9")
        );
        let invalid_scratchpads = EXAMPLE_CONFIG.edited(
            "  [\"Super+Alt+7\"], [\"Super+Alt+8\"], [\"Super+Alt+9\"],\n]",
            "  [\"Super+Alt+7\"], [\"Super+Alt+8\"],\n]",
        );
        assert!(
            parse(&invalid_scratchpads)
                .unwrap_err()
                .contains("numbered_scratchpads")
        );
    }

    /// The two halves of the fallback have to say the same thing: the
    /// `FALLBACK_CONFIG` text, which a `config.toml` merges over, and the
    /// `Default` impls, which are all a `config.d/` drop-in that owns a section
    /// whole ever sees. Nothing else stops them drifting apart.
    #[test]
    fn the_fallback_and_the_compiled_defaults_agree() {
        let fallback = parse(FALLBACK_CONFIG).unwrap();
        let empty = parse("").unwrap();

        assert_eq!(fallback.bindings, empty.bindings);
        assert_eq!(fallback.binding_commands, empty.binding_commands);
        assert_eq!(fallback.appearance, empty.appearance);
        assert_eq!(fallback.animations, empty.animations);
        assert_eq!(fallback.input, empty.input);
        assert_eq!(fallback.layout, empty.layout);
        assert_eq!(fallback.overview, empty.overview);
        assert_eq!(fallback.backend, empty.backend);
        assert_eq!(fallback.security, empty.security);
    }

    /// What a session that lost its config is left holding: move around, open a
    /// terminal, close a window, log out. Nothing decorative, and nothing that
    /// needs a second keypress to explain itself.
    /// What a shell lists must be what the config accepts, with the keys an
    /// unmentioned action really gets.
    #[test]
    fn default_bindings_name_every_configurable_action() {
        let defaults = default_bindings();
        assert_eq!(defaults.len(), DEFAULT_BINDINGS.len() + 4);
        for (name, _) in &defaults {
            let source = match name.strip_prefix("workspace.") {
                Some(key) => format!("[bindings.workspace]\n{key} = []\n"),
                None => format!("[bindings]\n{name} = []\n"),
            };
            assert!(parse(&source).is_ok(), "{name} is not a binding key");
        }
        let close = defaults.iter().find(|(name, _)| *name == "close_window");
        assert_eq!(
            close.map(|(_, keys)| *keys),
            Some(["Super+q", "Super+BackSpace"].as_slice())
        );
    }

    #[test]
    fn the_fallback_is_navigation_and_a_terminal() {
        let fallback = parse(FALLBACK_CONFIG).unwrap();

        assert_eq!(fallback.appearance.gaps, 0);
        assert_eq!(fallback.appearance.focus_ring_width, 0);
        assert_eq!(fallback.appearance.corner_radius, 0);
        assert!(!fallback.appearance.blur_enabled());
        assert!(!fallback.appearance.shadow_enabled());
        assert_eq!(fallback.appearance.window_opacity(), 1.0);
        assert!(!fallback.animations.active());
        // Not decoration, so the fallback keeps these three on.
        assert!(fallback.input.middle_click_paste);
        assert!(fallback.backend.direct_scanout);
        assert_eq!(fallback.security, SecurityConfig::default());
        assert!(fallback.autostart.is_empty());
        assert!(fallback.scratchpads.is_empty());

        assert_eq!(fallback.binding_commands, [["kitty", "--single-instance"]]);
        // Four focus, four swap, close and quit; then nine workspace switch and
        // nine move slots, and the terminal.
        assert_eq!(fallback.bindings.len(), 8 * 2 + 2 + 1 + 18 + 1);

        let logo = ModifiersState {
            logo: true,
            ..Default::default()
        };
        let key = |name| xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE);
        assert_eq!(fallback.action(&logo, key("h")), Some(Action::FocusLeft));
        assert_eq!(
            fallback.action(&logo, key("1")),
            Some(Action::SwitchWorkspace(0))
        );
        assert_eq!(fallback.action(&logo, key("q")), Some(Action::CloseWindow));
        assert_eq!(
            fallback.action(&logo, key("Return")),
            Some(Action::LaunchCommand(0))
        );
        // Everything past "not stuck" waits for a config.
        assert_eq!(fallback.action(&logo, key("o")), None);
        assert_eq!(fallback.action(&logo, key("Tab")), None);
        assert_eq!(fallback.action(&logo, key("backslash")), None);
    }

    #[test]
    fn vrr_policy_matches_fullscreen_state() {
        assert!(!VrrPolicy::Never.enabled(true));
        assert!(!VrrPolicy::Automatic.enabled(false));
        assert!(VrrPolicy::Automatic.enabled(true));
        assert!(VrrPolicy::Always.enabled(false));

        let with_monitors = format!("{EXAMPLE_CONFIG}{MONITORS}");
        let config =
            parse(&with_monitors.edited("vrr = \"automatic\"", "vrr = \"never\"")).unwrap();
        assert_eq!(config.monitors[0].vrr, VrrPolicy::Never);

        let config = parse(&with_monitors.edited("vrr = \"automatic\"\n", "")).unwrap();
        assert!(
            config
                .monitors
                .iter()
                .all(|monitor| monitor.vrr == VrrPolicy::Automatic)
        );
    }

    #[test]
    fn parses_and_validates_autostart() {
        let configured = EXAMPLE_CONFIG.edited(
            "commands = [\n  # [\"swaybg\", \"-i\", \"/absolute/path/to/wallpaper.png\", \"-m\", \"fill\"],\n  # [\"waybar\"],\n]",
            "commands = [[\"swaybg\", \"-m\", \"fill\"], [\"waybar\"]]",
        );
        assert_eq!(
            parse(&configured).unwrap().autostart,
            [
                vec!["swaybg".to_string(), "-m".to_string(), "fill".to_string()],
                vec!["waybar".to_string()]
            ]
        );

        let empty = EXAMPLE_CONFIG.edited(
            "commands = [\n  # [\"swaybg\", \"-i\", \"/absolute/path/to/wallpaper.png\", \"-m\", \"fill\"],\n  # [\"waybar\"],\n]",
            "commands = [[]]",
        );
        assert!(parse(&empty).unwrap_err().contains("contain an executable"));

        let blank = EXAMPLE_CONFIG.edited(
            "commands = [\n  # [\"swaybg\", \"-i\", \"/absolute/path/to/wallpaper.png\", \"-m\", \"fill\"],\n  # [\"waybar\"],\n]",
            "commands = [[\"  \"]]",
        );
        assert!(parse(&blank).unwrap_err().contains("contain an executable"));
    }

    #[test]
    fn parses_and_validates_command_bindings() {
        let configured = EXAMPLE_CONFIG.edited(
            "# \"Super+d\" = [\"fuzzel\"]",
            "\"Super+d\" = [\"fuzzel\", \"--show-actions\"]",
        );
        let config = parse(&configured).unwrap();
        assert_eq!(
            config.binding_commands,
            [
                vec!["kitty".to_string(), "--single-instance".to_string()],
                vec!["fuzzel".to_string(), "--show-actions".to_string()]
            ]
        );
        assert_eq!(pressed(&config, "Super+d"), Some(Action::LaunchCommand(1)));

        let empty = EXAMPLE_CONFIG.edited("# \"Super+d\" = [\"fuzzel\"]", "\"Super+d\" = []");
        assert!(parse(&empty).unwrap_err().contains("contain an executable"));

        let blank = EXAMPLE_CONFIG.edited("# \"Super+d\" = [\"fuzzel\"]", "\"Super+d\" = [\"  \"]");
        assert!(parse(&blank).unwrap_err().contains("contain an executable"));

        let duplicate =
            EXAMPLE_CONFIG.edited("# \"Super+d\" = [\"fuzzel\"]", "\"Super+h\" = [\"fuzzel\"]");
        assert!(
            parse(&duplicate)
                .unwrap_err()
                .contains("more than one action")
        );
    }

    /// A scratch config tree with `config.toml` and a `config.d/` beside it.
    /// A temporary directory that removes itself.
    ///
    /// Through `Drop`, so it goes even when the test panics. The seven
    /// `remove_dir_all` calls this replaces were all the last statement of a
    /// test, which is exactly where a failure never reaches them - so every
    /// failing run used to leave a `/tmp/paw2-*` behind.
    struct Tree(PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl std::ops::Deref for Tree {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for Tree {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    fn temp_dir(label: &str) -> Tree {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Tree(env::temp_dir().join(format!("paw2-{label}-{}-{nonce}", std::process::id())))
    }

    /// [`temp_dir`], already holding a `config.toml` and an empty `config.d/`.
    fn config_tree(label: &str) -> Tree {
        let root = temp_dir(label);
        fs::create_dir_all(root.join(OVERLAY_DIR)).unwrap();
        fs::write(root.join("config.toml"), EXAMPLE_CONFIG).unwrap();
        root
    }

    /// Write `source` and stamp it with a fixed past mtime, so two successive
    /// edits are indistinguishable by timestamp.
    fn write_backdated(path: &Path, source: &str) {
        fs::write(path, source).unwrap();
        let when = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn watcher_at(root: &Path) -> ConfigWatcher {
        ConfigWatcher {
            path: root.join("config.toml"),
            sources: Vec::new(),
            document: toml::Value::Table(toml::Table::new()),
        }
    }

    #[test]
    fn layout_names_round_trip_through_the_config_spelling() {
        // `name` is what the control socket reports and accepts, so it has to
        // stay the spelling serde reads back - including the underscore.
        for layout in [
            LayoutMode::Scrolling,
            LayoutMode::Dwindle,
            LayoutMode::MasterStack,
            LayoutMode::Monocle,
        ] {
            let quoted = format!("\"{}\"", layout.name());
            assert_eq!(
                serde_json::from_str::<LayoutMode>(&quoted).unwrap(),
                layout,
                "{}",
                layout.name()
            );
        }
    }

    #[test]
    fn merges_tables_and_replaces_arrays() {
        let mut base = toml::from_str::<toml::Value>(
            "[a]\nkept = 1\nreplaced = 2\n[a.deep]\nkept = 3\nreplaced = 4\nlist = [1, 2, 3]\n",
        )
        .unwrap();
        let overlay = toml::from_str::<toml::Value>(
            "[a]\nreplaced = 20\nadded = 30\n[a.deep]\nreplaced = 40\nlist = [9]\n",
        )
        .unwrap();
        merge(&mut base, overlay);

        let a = base.get("a").unwrap();
        assert_eq!(a.get("kept").unwrap().as_integer(), Some(1));
        assert_eq!(a.get("replaced").unwrap().as_integer(), Some(20));
        assert_eq!(a.get("added").unwrap().as_integer(), Some(30));
        let deep = a.get("deep").unwrap();
        assert_eq!(deep.get("kept").unwrap().as_integer(), Some(3));
        assert_eq!(deep.get("replaced").unwrap().as_integer(), Some(40));
        // Arrays are complete statements: the overlay's list wins outright
        // rather than appending to the three entries underneath it.
        assert_eq!(deep.get("list").unwrap().as_array().unwrap().len(), 1);
    }

    /// A nested table names its *parent* section. Writing only
    /// `[bindings.workspace]` therefore hands the drop-in all of `[bindings]`,
    /// and the flat keys in `config.toml` are gone - which is surprising enough
    /// that the README calls it out.
    #[test]
    fn a_nested_table_takes_over_its_whole_parent_section() {
        let root = temp_dir("overlay-nested");
        fs::create_dir_all(root.join(OVERLAY_DIR)).unwrap();
        fs::write(
            root.join("config.toml"),
            "[bindings]\ntoggle_overview = [\"Super+o\"]\n",
        )
        .unwrap();
        fs::write(
            root.join(OVERLAY_DIR).join("keys.toml"),
            "[bindings.workspace]\nprevious = [\"Super+bracketleft\"]\n",
        )
        .unwrap();

        let config = watcher_at(&root).reload().unwrap().unwrap();
        assert_eq!(
            pressed(&config, "Super+bracketleft"),
            Some(Action::PreviousWorkspace)
        );
        assert_eq!(pressed(&config, "Super+o"), None);
    }

    #[test]
    fn the_last_drop_in_to_name_a_section_owns_it_whole() {
        let root = config_tree("overlay-order");
        // Neither drop-in carries `layout` or `bindings`; the compiled
        // fallback is the bottom layer under both.
        fs::write(
            root.join(OVERLAY_DIR).join("10-first.toml"),
            "[appearance]\ngaps = 40\ncorner_radius = 3\n",
        )
        .unwrap();
        fs::write(
            root.join(OVERLAY_DIR).join("20-second.toml"),
            "[appearance]\ngaps = 41\n",
        )
        .unwrap();

        let config = watcher_at(&root).reload().unwrap().unwrap();
        // Later filename wins the section ...
        assert_eq!(config.appearance.gaps, 41);
        // ... whole: the earlier drop-in's corner_radius goes with it, back to
        // the compiled default rather than lingering under the new owner.
        assert_eq!(config.appearance.corner_radius, 0);
        // A section nobody claimed is still config.toml's.
        assert_eq!(config.layout.scrolling.column_width, 0.6);
    }

    #[test]
    fn a_drop_in_section_replaces_config_toml_rather_than_merging_into_it() {
        let root = config_tree("overlay-owns");
        // config.toml sets both halves of the section, as a hand-written one does.
        fs::write(
            root.join("config.toml"),
            EXAMPLE_CONFIG
                .edited("gaps = 15", "gaps = 40")
                .edited("focus_follows_mouse = false", "focus_follows_mouse = true")
                .edited(
                    "center_focused_column = false",
                    "center_focused_column = true",
                ),
        )
        .unwrap();
        // The drop-in claims [layout] while naming only the one key it has a
        // control for. Partial sections are legal because every field defaults.
        fs::write(
            root.join(OVERLAY_DIR).join("settings.toml"),
            "[layout]\ncolumn_width = 0.35\n",
        )
        .unwrap();

        let config = watcher_at(&root).reload().unwrap().unwrap();
        assert_eq!(config.layout.scrolling.column_width, 0.35);
        // The claimed section comes from the drop-in entirely: config.toml's
        // `center_focused_column` is inert, not merged underneath.
        assert!(!config.layout.scrolling.center_focused_column);
        // ... and the keys it never named fall back to the compiled defaults.
        assert_eq!(config.layout.enabled_layouts, default_enabled_layouts());
        // Sections the drop-in did not claim are untouched.
        assert_eq!(config.appearance.gaps, 40);
        assert!(config.input.focus_follows_mouse);
    }

    #[test]
    fn watches_drop_ins_being_added_edited_and_removed() {
        let root = config_tree("overlay-watch");
        let drop_in = root.join(OVERLAY_DIR).join("settings.toml");
        let mut watcher = watcher_at(&root);
        assert_eq!(
            watcher.reload().unwrap().unwrap().appearance.gaps,
            15,
            "the default config alone"
        );
        assert!(watcher.reload().unwrap().is_none());

        // Added. The file count moved even though config.toml did not.
        fs::write(&drop_in, "[appearance]\ngaps = 40\n").unwrap();
        assert_eq!(watcher.reload().unwrap().unwrap().appearance.gaps, 40);

        // Edited.
        fs::write(&drop_in, "[appearance]\ngaps = 41\n").unwrap();
        assert_eq!(watcher.reload().unwrap().unwrap().appearance.gaps, 41);

        // Rewritten with identical bytes: a save that changed nothing must not
        // churn the compositor, even though the mtime moved.
        fs::write(&drop_in, "[appearance]\ngaps = 41\n").unwrap();
        assert!(watcher.reload().unwrap().is_none());

        // Removed - back to what config.toml says.
        fs::remove_file(&drop_in).unwrap();
        assert_eq!(watcher.reload().unwrap().unwrap().appearance.gaps, 15);
    }

    #[test]
    fn a_broken_drop_in_names_itself_and_leaves_the_config_alone() {
        let root = config_tree("overlay-broken");
        let drop_in = root.join(OVERLAY_DIR).join("settings.toml");
        let mut watcher = watcher_at(&root);
        watcher.reload().unwrap().unwrap();

        fs::write(&drop_in, "[appearance]\ngaps = \"forty\"\n").unwrap();
        let error = watcher.reload().unwrap_err().to_string();
        assert!(error.contains("settings.toml"), "{error}");

        // The caller keeps the last good config, and a fixed file recovers
        // without needing config.toml to be touched.
        fs::write(&drop_in, "[appearance]\ngaps = 40\n").unwrap();
        assert_eq!(watcher.reload().unwrap().unwrap().appearance.gaps, 40);
    }

    #[test]
    fn a_broken_config_toml_is_not_blamed_on_a_drop_in() {
        let root = config_tree("overlay-blame");
        let drop_in = root.join(OVERLAY_DIR).join("settings.toml");
        fs::write(&drop_in, "[input]\nfocus_follows_mouse = true\n").unwrap();
        let mut watcher = watcher_at(&root);
        watcher.reload().unwrap().unwrap();

        // A hand edit to config.toml that fails validation, not parsing.
        let config = root.join("config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, text.replace("gaps = 15", "gaps = 999")).unwrap();
        let error = watcher.reload().unwrap_err().to_string();
        assert!(
            error.contains("config.toml") && !error.contains("settings.toml"),
            "{error}"
        );

        // And the drop-in is named when it is the one at fault.
        fs::write(&config, text).unwrap();
        fs::write(&drop_in, "[appearance]\ngaps = 999\n").unwrap();
        let error = watcher.reload().unwrap_err().to_string();
        assert!(
            error.contains("settings.toml") && !error.contains("config.toml:"),
            "{error}"
        );
    }

    #[test]
    fn a_rejected_drop_in_falls_back_to_config_toml_at_startup() {
        // The real failure this exists for: the settings UI wrote a focus ring
        // wider than the user's gaps, and dropping the whole config took
        // `autostart` with it - so the panel that would have shown the error
        // was the one thing that could not start.
        let root = config_tree("overlay-rejected");
        // A fragment, not a whole config: every layer merges over FALLBACK_CONFIG.
        fs::write(
            root.join("config.toml"),
            "[autostart]\ncommands = [[\"waybar\"]]\n",
        )
        .unwrap();
        let drop_in = root.join(OVERLAY_DIR).join("settings.toml");
        fs::write(&drop_in, "[appearance]\nfocus_ring_width = 17\n").unwrap();
        let mut watcher = watcher_at(&root);

        let error = watcher.reload().unwrap_err().to_string();
        assert!(error.contains("focus_ring_width"), "{error}");

        // config.toml alone still parses, autostart included, and that document
        // is what a settings tool is shown.
        let config = watcher.base_only().unwrap();
        assert_eq!(config.autostart, [["waybar"]]);
        assert_eq!(config.appearance.focus_ring_width, 0);
        // The rejected section never reaches the document a settings tool is shown.
        assert!(watcher.document().get("appearance").is_none());

        // Fixing the drop-in recovers the full merge, with config.toml untouched.
        fs::write(&drop_in, "[appearance]\ngaps = 40\nfocus_ring_width = 3\n").unwrap();
        let config = watcher.reload().unwrap().unwrap();
        assert_eq!(config.appearance.focus_ring_width, 3);
        assert_eq!(config.autostart, [["waybar"]]);
    }

    #[test]
    fn creates_default_without_overwriting() {
        let root = temp_dir("config-test");
        let path = root.join("paw2/config.toml");

        create_default(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), FALLBACK_CONFIG);

        fs::write(&path, "custom = true").unwrap();
        create_default(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "custom = true");
    }

    #[test]
    fn reloads_only_changed_valid_config() {
        let root = temp_dir("reload-test");
        let path = root.join("config.toml");
        fs::create_dir_all(&root).unwrap();
        let with_monitors = format!("{EXAMPLE_CONFIG}{MONITORS}");
        fs::write(&path, &with_monitors).unwrap();

        let mut watcher = ConfigWatcher {
            path: path.clone(),
            sources: vec![with_monitors.clone()],
            document: toml::Value::Table(toml::Table::new()),
        };
        assert!(watcher.reload().unwrap().is_none());

        // An edit that does not move the file's mtime forward must still be
        // seen: the gate is the file's content, not its timestamp. Both writes
        // below land on the same backdated mtime with the layer count
        // unchanged, which is precisely what a timestamp gate calls "no change".
        write_backdated(&path, &with_monitors.edited("gaps = 15", "gaps = 16"));
        assert!(watcher.reload().unwrap().is_some());
        write_backdated(&path, &with_monitors);
        assert!(watcher.reload().unwrap().is_some());

        let changed = with_monitors
            .edited("column_width = 0.6", "column_width = 0.7")
            .edited("resolution = [2560, 1440]", "resolution = [1920, 1080]")
            .edited(
                "# \"Super+d\" = [\"fuzzel\"]",
                "\"Super+d\" = [\"fuzzel\"]",
            )
            .edited(
                "commands = [\n  # [\"swaybg\", \"-i\", \"/absolute/path/to/wallpaper.png\", \"-m\", \"fill\"],\n  # [\"waybar\"],\n]",
                "commands = [[\"waybar\"]]",
            );
        fs::write(&path, changed).unwrap();
        let updated = watcher.reload().unwrap().unwrap();
        let mut active = parse(&with_monitors).unwrap();
        assert!(active.apply_runtime(updated));
        assert_eq!(active.layout.scrolling.column_width, 0.7);
        assert_eq!(active.monitors[0].resolution, Some([1920, 1080]));
        assert!(active.autostart.is_empty());
        assert!(
            active
                .binding_commands
                .iter()
                .any(|command| command[0] == "fuzzel")
        );

        let updated =
            parse(&with_monitors.edited(CLIPBOARD, "clipboard_clients = [\"wl-paste\"]\n"))
                .unwrap();
        assert!(active.apply_runtime(updated));
        assert_eq!(active.security, SecurityConfig::default());

        // Turning primary selection off reaches the running config without a
        // restart; `Paw2::set_middle_click_paste` carries it to the global.
        let updated =
            parse(&with_monitors.edited("middle_click_paste = true", "middle_click_paste = false"))
                .unwrap();
        assert!(!active.apply_runtime(updated));
        assert!(!active.input.middle_click_paste);
        let updated = parse(&with_monitors).unwrap();
        assert!(!active.apply_runtime(updated));
        assert!(active.input.middle_click_paste);

        let updated = parse(
            &with_monitors.edited("focus_follows_mouse = false", "focus_follows_mouse = true"),
        )
        .unwrap();
        assert!(!active.apply_runtime(updated));
        assert!(active.input.focus_follows_mouse);

        let updated = parse(&format!(
            "{with_monitors}\n[theme]\ncursor_theme = \"Breeze\"\n"
        ))
        .unwrap();
        assert!(!active.apply_runtime(updated));
        assert_eq!(active.theme.cursor_theme.as_deref(), Some("Breeze"));

        let updated = parse(&format!(
            "{with_monitors}\n[theme]\nicon_theme = \"Papirus\"\ngtk_theme = \"Breeze\"\n"
        ))
        .unwrap();
        assert!(!active.apply_runtime(updated));
        assert_eq!(active.theme.icon_theme.as_deref(), Some("Papirus"));
        assert_eq!(active.theme.gtk_theme.as_deref(), Some("Breeze"));

        let updated = parse(&format!(
            "{with_monitors}\n[theme]\nqt_style = \"Fusion\"\n"
        ))
        .unwrap();
        assert!(active.apply_runtime(updated));
        assert_eq!(active.theme.qt_style, None);

        let updated = parse(&format!("{with_monitors}\n[theme]\nfont = \"Sans 12\"\n")).unwrap();
        assert!(active.apply_runtime(updated));
        assert_eq!(active.theme.font, None);

        let updated = parse(&format!(
            "{with_monitors}\n[theme]\ntitlebar_font = \"Inter\"\n"
        ))
        .unwrap();
        assert!(!active.apply_runtime(updated));
        assert_eq!(active.theme.titlebar_font.as_deref(), Some("Inter"));

        fs::write(&path, "not toml").unwrap();
        assert!(watcher.reload().is_err());
        assert!(watcher.reload().unwrap().is_none());

        fs::write(&path, &with_monitors).unwrap();
        assert!(watcher.reload().unwrap().is_some());
    }

    #[test]
    fn reloads_live_monitor_fields_but_preserves_restart_only_fields() {
        let source = format!("{EXAMPLE_CONFIG}{MONITORS}");
        let mut active = parse(&source).unwrap();
        let updated = parse(&format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS
                .replacen("resolution = [2560, 1440]", "resolution = [1920, 1080]", 1)
                .replacen("refresh = 120.0", "refresh = 144.0", 1)
                .replacen("scale = 1.0", "scale = 1.25", 1)
                .replacen("transform = \"normal\"", "transform = \"90\"", 1)
        ))
        .unwrap();

        assert!(!active.apply_runtime(updated));
        assert_eq!(active.monitors[0].resolution, Some([1920, 1080]));
        assert_eq!(active.monitors[0].refresh, Some(144.0));
        assert_eq!(active.monitors[0].scale, 1.25);
        assert_eq!(active.monitors[0].transform, Transform::_90);

        let updated = parse(&format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS.replacen("position = [0, 0]", "position = [100, 0]", 1)
        ))
        .unwrap();
        assert!(!active.apply_runtime(updated));
        assert_eq!(active.monitors[0].position, Some([100, 0]));
        assert_eq!(active.monitors[0].scale, 1.0);
        assert_eq!(active.monitors[0].transform, Transform::Normal);

        let updated = parse(&format!(
            "{EXAMPLE_CONFIG}{}",
            MONITORS.replacen("vrr = \"automatic\"", "vrr = \"always\"", 1)
        ))
        .unwrap();
        assert!(active.apply_runtime(updated));
        assert_eq!(active.monitors[0].vrr, VrrPolicy::Automatic);
    }

    #[test]
    fn parses_and_validates_scratchpads() {
        let source = format!(
            "{}\n[scratchpads.term]\ncommand = [\"kitty\", \"--class\", \"paw-term\"]\napp_id = \"paw-term\"\nedge = \"bottom\"\nsize = [70, 55]\nposition = [15, 20]\nmargin = 12\n",
            EXAMPLE_CONFIG.edited(
                "# \"Super+grave\" = \"terminal\"",
                "\"Super+grave\" = \"term\""
            )
        );
        let config = parse(&source).unwrap();
        assert_eq!(config.scratchpads.len(), 1);
        assert_eq!(config.scratchpads[0].edge, ScratchpadEdge::Bottom);
        assert_eq!(config.scratchpads[0].size, [70.0, 55.0]);
        assert_eq!(config.scratchpads[0].position, Some([15.0, 20.0]));
        assert_eq!(
            pressed(&config, "Super+grave"),
            Some(Action::ToggleScratchpad(0))
        );

        let invalid = source.edited("size = [70, 55]", "size = [101, 55]");
        assert!(parse(&invalid).unwrap_err().contains("between 1 and 100"));
    }
}
