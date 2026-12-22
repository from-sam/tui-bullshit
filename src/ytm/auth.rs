//! Optional authentication from browser cookies.
//!
//! Search works anonymously. Cookies unlock Premium quality and age-restricted
//! tracks, and are what YouTube Music's own web client sends. Two file formats
//! are accepted, because both reference projects end up needing cookies:
//!
//! * a raw `Cookie:` header value (`name=value; name2=value2`), and
//! * a Netscape `cookies.txt` export, which yt-dlp (and so mpv) can also read.

use std::fs;
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};

pub const ORIGIN: &str = "https://music.youtube.com";

#[derive(Clone, PartialEq, Eq)]
pub struct Auth {
    cookie_header: String,
    sapisid: String,
    /// Set when the source was a Netscape file that mpv's yt-dlp can reuse.
    netscape_path: Option<PathBuf>,
}

// Never print cookie values, even in debug output.
impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth").finish_non_exhaustive()
    }
}

impl Auth {
    /// Parses either supported format. Returns an error if no `SAPISID`
    /// cookie is present, since requests cannot be signed without it.
    pub fn parse(text: &str) -> Result<Self, String> {
        let netscape = looks_like_netscape(text);
        let pairs = if netscape {
            parse_netscape(text)
        } else {
            parse_header(text)
        };
        let sapisid = pairs
            .iter()
            .find(|(name, _)| name == "__Secure-3PAPISID")
            .or_else(|| pairs.iter().find(|(name, _)| name == "SAPISID"))
            .map(|(_, value)| value.clone())
            .ok_or("no SAPISID cookie found (are you signed in to music.youtube.com?)")?;
        let cookie_header = pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(Self {
            cookie_header,
            sapisid,
            netscape_path: None,
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("cannot read `{}`: {error}", path.display()))?;
        let mut auth = Self::parse(&text)?;
        if looks_like_netscape(&text) {
            auth.netscape_path = Some(path.to_path_buf());
        }
        Ok(auth)
    }

    pub fn cookie_header(&self) -> &str {
        &self.cookie_header
    }

    /// File that can be passed to yt-dlp's `--cookies`, if there is one.
    pub fn netscape_path(&self) -> Option<&Path> {
        self.netscape_path.as_deref()
    }

    /// `Authorization` header value: `SAPISIDHASH <ts>_<sha1(ts SAPISID origin)>`.
    pub fn authorization(&self, unix_seconds: u64) -> String {
        let mut hasher = Sha1::new();
        hasher.update(format!("{unix_seconds} {} {ORIGIN}", self.sapisid));
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("SAPISIDHASH {unix_seconds}_{hex}")
    }
}

/// `$YTM_TUI_COOKIES`, else `$XDG_CONFIG_HOME/ytm-tui/cookies.txt`, else
/// `~/.config/ytm-tui/cookies.txt`.
pub fn default_cookie_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("YTM_TUI_COOKIES") {
        return Some(PathBuf::from(path));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("ytm-tui").join("cookies.txt"))
}

fn looks_like_netscape(text: &str) -> bool {
    text.lines()
        .any(|line| !line.starts_with('#') && line.split('\t').count() >= 7)
}

fn parse_netscape(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            // `#HttpOnly_` lines are real cookies; other `#` lines are comments.
            let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
            if line.starts_with('#') {
                return None;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 7 || !fields[0].contains("youtube.com") {
                return None;
            }
            Some((fields[5].to_string(), fields[6].trim().to_string()))
        })
        .collect()
}

fn parse_header(text: &str) -> Vec<(String, String)> {
    let text = text.trim();
    let text = text
        .strip_prefix("Cookie:")
        .or_else(|| text.strip_prefix("cookie:"))
        .unwrap_or(text);
    text.split(';')
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (!name.is_empty()).then(|| (name.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_cookie_header() {
        let auth = Auth::parse("Cookie: VISITOR=abc; SAPISID=secret; HSID=h").unwrap();
        assert_eq!(auth.cookie_header(), "VISITOR=abc; SAPISID=secret; HSID=h");
        assert!(auth.netscape_path().is_none());
    }

    #[test]
    fn parses_netscape_exports_including_httponly_lines() {
        let text = "# Netscape HTTP Cookie File\n\
            .youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\tsecret\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tsid-value\n\
            .example.com\tTRUE\t/\tTRUE\t0\tOTHER\tnope\n";
        let auth = Auth::parse(text).unwrap();
        assert_eq!(auth.cookie_header(), "SAPISID=secret; SID=sid-value");
    }

    #[test]
    fn missing_sapisid_is_an_error() {
        assert!(Auth::parse("HSID=only").is_err());
    }

    #[test]
    fn sapisidhash_matches_the_documented_construction() {
        let auth = Auth::parse("SAPISID=secret").unwrap();
        // sha1("1700000000 secret https://music.youtube.com")
        assert_eq!(
            auth.authorization(1_700_000_000),
            "SAPISIDHASH 1700000000_d2a0deeb95ea263a68778d9e9ac8840dce59d800"
        );
    }

    #[test]
    fn debug_output_hides_cookie_values() {
        let auth = Auth::parse("SAPISID=topsecret").unwrap();
        assert!(!format!("{auth:?}").contains("topsecret"));
    }
}
