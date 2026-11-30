//! User settings: `~/.config/mail/config` (or `$XDG_CONFIG_HOME/mail/config`), one `key = value` per line, `#` for comments.
//! Same style as the author's terminal app (mTerm). Read once at startup; bad lines are reported and ignored.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boost { Auto, On, Off }

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Body font for Text and Rich; None = the system font.
    pub text_font: Option<String>,
    /// Font for monospaced runs in Rich (code, aligned text); None = the system monospaced font. Default: the system monospaced font.
    pub mono_font: Option<String>,
    pub font_size: f64,
    /// Extra space between lines in points (Thai marks need room).
    pub line_gap: f64,
    /// Slightly thicker light-on-dark text: auto = only on dark appearance AND a non-retina screen.
    pub weight_boost: Boost,
    /// Stroke added around glyphs when the boost is active, in percent of the font size.
    pub boost: f64,
    /// A message you keep open this many seconds is marked read (and the server told). None = never automatically (the Message menu still can).
    pub mark_read_after: Option<f64>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { text_font: None, mono_font: None, font_size: 13.0, line_gap: 2.0, weight_boost: Boost::Auto, boost: 1.0, mark_read_after: Some(0.5) }
    }
}

fn number(v: &str, lo: f64, hi: f64) -> Result<f64, String> {
    let n: f64 = v.parse().map_err(|_| format!("`{v}` is not a number"))?;
    if !n.is_finite() || n < lo || n > hi { return Err(format!("{v} is outside {lo}..{hi}")); }
    Ok(n)
}

fn family(v: &str) -> Option<String> { if v.is_empty() || v.eq_ignore_ascii_case("system") { None } else { Some(v.to_string()) } }

impl Settings {
    /// Parse the file text. Returns the settings and one warning per ignored line.
    pub fn parse(text: &str) -> (Settings, Vec<String>) {
        let mut s = Settings::default();
        let mut warn = vec![];
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            let Some((k, v)) = line.split_once('=') else { warn.push(format!("line {}: expected key = value", n + 1)); continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').trim());
            let r: Result<(), String> = match k.as_str() {
                "text_font" => { s.text_font = family(v); Ok(()) }
                "mono_font" | "source_font" => { s.mono_font = family(v); Ok(()) }
                "font_size" => number(v, 8.0, 40.0).map(|x| s.font_size = x),
                "line_gap" => number(v, 0.0, 20.0).map(|x| s.line_gap = x),
                "boost" => number(v, 0.0, 5.0).map(|x| s.boost = x),
                "mark_read_after" => match v.to_ascii_lowercase().as_str() {
                    "off" | "never" | "no" => { s.mark_read_after = None; Ok(()) }
                    _ => number(v, 0.0, 60.0).map(|x| s.mark_read_after = Some(x)),
                },
                "weight_boost" => match v.to_ascii_lowercase().as_str() {
                    "auto" => { s.weight_boost = Boost::Auto; Ok(()) }
                    "on" | "true" | "yes" => { s.weight_boost = Boost::On; Ok(()) }
                    "off" | "false" | "no" => { s.weight_boost = Boost::Off; Ok(()) }
                    _ => Err(format!("`{v}`: use auto, on or off")),
                },
                _ => Err(format!("unknown key `{k}`")),
            };
            if let Err(e) = r { warn.push(format!("line {}: {e}", n + 1)); }
        }
        (s, warn)
    }

    pub fn path() -> std::path::PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
        base.join("mail").join("config")
    }

    /// Settings from the file (defaults when it does not exist). Warnings go to stderr.
    pub fn load() -> Settings {
        let Ok(text) = std::fs::read_to_string(Self::path()) else { return Settings::default() };
        let (s, warn) = Settings::parse(&text);
        for w in warn { eprintln!("mail config: {w}"); }
        s
    }

    /// Create the file from the template when it does not exist (never overwrites).
    pub fn ensure_file(path: &std::path::Path) -> std::io::Result<()> {
        if path.exists() { return Ok(()); }
        if let Some(d) = path.parent() { std::fs::create_dir_all(d)?; }
        std::fs::write(path, Self::template())
    }

    /// The commented template written by Cmd+, when no file exists yet.
    pub fn template() -> String {
        let d = Settings::default();
        format!("# mMail settings. Read at startup: restart the app after editing. Cmd +/-/0 zooms a window.\n\
# text_font / mono_font: a font family name, or `system`.\n\
text_font = system\n\
mono_font = {}\n\
font_size = {}\n\
# extra points between lines (Thai marks need room)\n\
line_gap = {}\n\
# thicker light-on-dark text: auto (dark appearance on a non-retina screen), on or off\n\
weight_boost = auto\n\
boost = {}\n\
# seconds a message stays open before it is marked read (0 = at once), or `off`. Marking tells the IMAP server too.\n\
mark_read_after = {}\n", d.mono_font.as_deref().unwrap_or("system"), d.font_size, d.line_gap, d.boost, d.mark_read_after.unwrap_or(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_values_and_reports_bad_lines() {
        let (s, w) = Settings::parse("text_font = \"Sarabun\"\nfont_size=14.5\nLine_Gap = 3\nweight_boost = on\nmono_font = system\n# c\n\nfont_size = 2\nbogus = 1\nnoequals\nboost = x\nweight_boost = maybe");
        assert_eq!((s.text_font.as_deref(), s.font_size, s.line_gap, s.weight_boost, s.mono_font.clone()), (Some("Sarabun"), 14.5, 3.0, Boost::On, None));
        assert_eq!(w.len(), 5, "{w:?}");
    }

    #[test]
    fn mark_read_after_takes_seconds_zero_or_off() {
        assert_eq!(Settings::default().mark_read_after, Some(0.5));
        assert_eq!(Settings::parse("mark_read_after = 2").0.mark_read_after, Some(2.0));
        assert_eq!(Settings::parse("mark_read_after = 0").0.mark_read_after, Some(0.0));
        assert_eq!(Settings::parse("mark_read_after = off").0.mark_read_after, None);
        let (s, w) = Settings::parse("mark_read_after = -1\nmark_read_after = soon");
        assert_eq!((s.mark_read_after, w.len()), (Some(0.5), 2), "bad values are reported and ignored");
    }

    #[test]
    fn the_template_parses_back_to_the_defaults() {
        let (s, w) = Settings::parse(&Settings::template());
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn ensure_file_creates_once_and_never_overwrites() {
        let d = std::env::temp_dir().join(format!("mailcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("sub").join("config");
        Settings::ensure_file(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), Settings::template());
        std::fs::write(&p, "font_size = 20\n").unwrap();
        Settings::ensure_file(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "font_size = 20\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_file_means_defaults() {
        assert_eq!(Settings::parse("").0, Settings::default());
    }
}
