use crate::ui::style::Color;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ColorScheme {
    Light,
    Dark,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Theme {
    mode: ThemeMode,
    light: ThemePalette,
    dark: ThemePalette,
    markers: bool,
    turn_stats: bool,
    placeholder: bool,
    traces: bool,
    #[serde(skip)]
    system_scheme: ColorScheme,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct ThemePalette {
    text: ThemeColor,
    border: ThemeColor,
    muted: ThemeColor,
    accent: ThemeColor,
    code_text: ThemeColor,
    code_background: ThemeColor,
    thinking_low: ThemeColor,
    thinking_medium: ThemeColor,
    thinking_high: ThemeColor,
    thinking_xhigh: ThemeColor,
    thinking_max: ThemeColor,
    tier: ThemeColor,
    user_background: ThemeColor,
    tool_background: ThemeColor,
    tool_success_background: ThemeColor,
    tool_failure_background: ThemeColor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ThemeColor(Color);

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ThemeFields {
    mode: ThemeMode,
    light: PaletteFields,
    dark: PaletteFields,
    markers: Option<bool>,
    turn_stats: Option<bool>,
    placeholder: Option<bool>,
    traces: Option<bool>,
    #[serde(flatten)]
    shared: PaletteFields,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PaletteFields {
    text: Option<ThemeColor>,
    border: Option<ThemeColor>,
    muted: Option<ThemeColor>,
    accent: Option<ThemeColor>,
    code_text: Option<ThemeColor>,
    code_background: Option<ThemeColor>,
    thinking_low: Option<ThemeColor>,
    thinking_medium: Option<ThemeColor>,
    thinking_high: Option<ThemeColor>,
    thinking_xhigh: Option<ThemeColor>,
    thinking_max: Option<ThemeColor>,
    tier: Option<ThemeColor>,
    user_background: Option<ThemeColor>,
    tool_background: Option<ThemeColor>,
    tool_success_background: Option<ThemeColor>,
    tool_failure_background: Option<ThemeColor>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ColorValue {
    Name(String),
    Index(u8),
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            mode: ThemeMode::Auto,
            light: ThemePalette::light(),
            dark: ThemePalette::dark(),
            markers: true,
            turn_stats: true,
            placeholder: true,
            traces: true,
            system_scheme: ColorScheme::Dark,
        }
    }
}

impl Theme {
    pub const fn mode(&self) -> ThemeMode {
        self.mode
    }

    pub const fn set_mode(&mut self, mode: ThemeMode) {
        self.mode = mode;
    }

    pub fn set_system_scheme(&mut self, scheme: ColorScheme) -> bool {
        if self.system_scheme == scheme {
            return false;
        }
        self.system_scheme = scheme;
        self.mode == ThemeMode::Auto
    }

    pub const fn markers(&self) -> bool {
        self.markers
    }

    pub const fn turn_stats(&self) -> bool {
        self.turn_stats
    }

    pub const fn placeholder(&self) -> bool {
        self.placeholder
    }

    pub const fn traces(&self) -> bool {
        self.traces
    }

    pub const fn text(&self) -> Color {
        self.palette().text.0
    }

    pub const fn border(&self) -> Color {
        self.palette().border.0
    }

    pub const fn muted(&self) -> Color {
        self.palette().muted.0
    }

    pub const fn accent(&self) -> Color {
        self.palette().accent.0
    }

    pub const fn code_text(&self) -> Color {
        self.palette().code_text.0
    }

    pub const fn code_background(&self) -> Color {
        self.palette().code_background.0
    }

    pub const fn thinking_low(&self) -> Color {
        self.palette().thinking_low.0
    }

    pub const fn thinking_medium(&self) -> Color {
        self.palette().thinking_medium.0
    }

    pub const fn thinking_high(&self) -> Color {
        self.palette().thinking_high.0
    }

    pub const fn thinking_xhigh(&self) -> Color {
        self.palette().thinking_xhigh.0
    }

    pub const fn thinking_max(&self) -> Color {
        self.palette().thinking_max.0
    }

    pub const fn tier(&self) -> Color {
        self.palette().tier.0
    }

    pub const fn user_background(&self) -> Color {
        self.palette().user_background.0
    }

    pub const fn tool_background(&self) -> Color {
        self.palette().tool_background.0
    }

    pub const fn tool_success_background(&self) -> Color {
        self.palette().tool_success_background.0
    }

    pub const fn tool_failure_background(&self) -> Color {
        self.palette().tool_failure_background.0
    }

    const fn palette(&self) -> &ThemePalette {
        match self.mode {
            ThemeMode::Light => &self.light,
            ThemeMode::Dark => &self.dark,
            ThemeMode::Auto => match self.system_scheme {
                ColorScheme::Light => &self.light,
                ColorScheme::Dark => &self.dark,
            },
        }
    }
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Light, Self::Dark];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

impl ThemePalette {
    const fn dark() -> Self {
        Self {
            text: ThemeColor(Color::Reset),
            border: ThemeColor(Color::DarkGray),
            muted: ThemeColor(Color::DarkGray),
            accent: ThemeColor(Color::Blue),
            code_text: ThemeColor(Color::Rgb(0xD7, 0xD7, 0xD7)),
            code_background: ThemeColor(Color::Rgb(0x26, 0x26, 0x26)),
            thinking_low: ThemeColor(Color::Gray),
            thinking_medium: ThemeColor(Color::Cyan),
            thinking_high: ThemeColor(Color::Yellow),
            tier: ThemeColor(Color::Yellow),
            thinking_xhigh: ThemeColor(Color::Red),
            thinking_max: ThemeColor(Color::Magenta),
            user_background: ThemeColor(Color::Reset),
            tool_background: ThemeColor(Color::Reset),
            tool_success_background: ThemeColor(Color::Reset),
            tool_failure_background: ThemeColor(Color::Reset),
        }
    }

    const fn light() -> Self {
        Self {
            text: ThemeColor(Color::Reset),
            border: ThemeColor(Color::DarkGray),
            muted: ThemeColor(Color::DarkGray),
            accent: ThemeColor(Color::Blue),
            code_text: ThemeColor(Color::Rgb(0x26, 0x26, 0x26)),
            code_background: ThemeColor(Color::Rgb(0xEE, 0xEE, 0xEE)),
            thinking_low: ThemeColor(Color::DarkGray),
            thinking_medium: ThemeColor(Color::Rgb(0x00, 0x78, 0x78)),
            thinking_high: ThemeColor(Color::Rgb(0x9A, 0x67, 0x00)),
            tier: ThemeColor(Color::Rgb(0x9A, 0x67, 0x00)),
            thinking_xhigh: ThemeColor(Color::Red),
            thinking_max: ThemeColor(Color::Magenta),
            user_background: ThemeColor(Color::Reset),
            tool_background: ThemeColor(Color::Reset),
            tool_success_background: ThemeColor(Color::Reset),
            tool_failure_background: ThemeColor(Color::Reset),
        }
    }

    fn apply(&mut self, fields: &PaletteFields) {
        self.text = fields.text.unwrap_or(self.text);
        self.border = fields.border.unwrap_or(self.border);
        self.muted = fields.muted.unwrap_or(self.muted);
        self.accent = fields.accent.unwrap_or(self.accent);
        self.code_text = fields.code_text.unwrap_or(self.code_text);
        self.code_background = fields.code_background.unwrap_or(self.code_background);
        self.thinking_low = fields.thinking_low.unwrap_or(self.thinking_low);
        self.thinking_medium = fields.thinking_medium.unwrap_or(self.thinking_medium);
        self.thinking_high = fields.thinking_high.unwrap_or(self.thinking_high);
        self.thinking_xhigh = fields.thinking_xhigh.unwrap_or(self.thinking_xhigh);
        self.thinking_max = fields.thinking_max.unwrap_or(self.thinking_max);
        self.tier = fields.tier.unwrap_or(self.tier);
        self.user_background = fields.user_background.unwrap_or(self.user_background);
        self.tool_background = fields.tool_background.unwrap_or(self.tool_background);
        self.tool_success_background = fields
            .tool_success_background
            .unwrap_or(self.tool_success_background);
        self.tool_failure_background = fields
            .tool_failure_background
            .unwrap_or(self.tool_failure_background);
    }
}

impl<'de> Deserialize<'de> for Theme {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let fields = ThemeFields::deserialize(deserializer)?;
        let mut light = ThemePalette::light();
        light.apply(&fields.shared);
        light.apply(&fields.light);
        let mut dark = ThemePalette::dark();
        dark.apply(&fields.shared);
        dark.apply(&fields.dark);
        Ok(Self {
            mode: fields.mode,
            light,
            dark,
            markers: fields.markers.unwrap_or(true),
            turn_stats: fields.turn_stats.unwrap_or(true),
            placeholder: fields.placeholder.unwrap_or(true),
            traces: fields.traces.unwrap_or(true),
            system_scheme: ColorScheme::Dark,
        })
    }
}

impl<'de> Deserialize<'de> for ThemeColor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = ColorValue::deserialize(deserializer)?;
        match value {
            ColorValue::Name(value) => Color::from_str(&value)
                .map(Self)
                .map_err(|_| de::Error::custom(format!("invalid terminal color `{value}`"))),
            ColorValue::Index(value) => Ok(Self(Color::Indexed(value))),
        }
    }
}

impl Serialize for ThemeColor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&ColorName(self.0).to_string())
    }
}

struct ColorName(Color);

impl fmt::Display for ColorName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Color::Reset => formatter.write_str("reset"),
            Color::Black => formatter.write_str("black"),
            Color::Red => formatter.write_str("red"),
            Color::Green => formatter.write_str("green"),
            Color::Yellow => formatter.write_str("yellow"),
            Color::Blue => formatter.write_str("blue"),
            Color::Magenta => formatter.write_str("magenta"),
            Color::Cyan => formatter.write_str("cyan"),
            Color::Gray => formatter.write_str("gray"),
            Color::DarkGray => formatter.write_str("dark-gray"),
            Color::LightRed => formatter.write_str("light-red"),
            Color::LightGreen => formatter.write_str("light-green"),
            Color::LightYellow => formatter.write_str("light-yellow"),
            Color::LightBlue => formatter.write_str("light-blue"),
            Color::LightMagenta => formatter.write_str("light-magenta"),
            Color::LightCyan => formatter.write_str("light-cyan"),
            Color::White => formatter.write_str("white"),
            Color::Rgb(red, green, blue) => write!(formatter, "#{red:02X}{green:02X}{blue:02X}"),
            Color::Indexed(index) => write!(formatter, "{index}"),
        }
    }
}
