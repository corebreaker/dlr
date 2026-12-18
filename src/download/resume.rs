//! What resuming needs: validators that tell whether a resource changed, `Content-Range`
//! parsing, and the control file kept next to a partial download.
//!
//! The control file `<name>.dlr` records which resource `<name>.part` holds: its URL, its
//! validator and its size. A later run resumes only if all three still match.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ureq::http::header::{ETAG, LAST_MODIFIED};
use ureq::http::{HeaderMap, HeaderName};

/// What tells whether a resource changed: a strong ETag, else its modification date. These are
/// the two kinds of value that `If-Range` accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Validator {
    ETag(String),
    LastModified(String),
}

impl Validator {
    pub fn of(headers: &HeaderMap) -> Option<Self> {
        // A weak ETag (`W/"…"`) cannot guard a range request.
        if let Some(etag) = header(headers, ETAG).filter(|etag| !etag.starts_with("W/")) {
            return Some(Self::ETag(etag.to_owned()));
        }
        header(headers, LAST_MODIFIED).map(|date| Self::LastModified(date.to_owned()))
    }

    pub fn value(&self) -> &str {
        match self {
            Self::ETag(value) | Self::LastModified(value) => value,
        }
    }
}

fn header(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    let value = headers.get(name)?.to_str().ok()?.trim();
    (!value.is_empty()).then_some(value)
}

/// A `Content-Range` header: `bytes 100-199/1000`, `bytes 100-199/*` or `bytes */1000`.
#[derive(Debug, PartialEq, Eq)]
pub struct ContentRange {
    /// First byte of the range; absent from the `*/size` form that comes with 416 answers.
    pub start: Option<u64>,
    /// Size of the whole resource, when the server knows it.
    pub total: Option<u64>,
}

impl ContentRange {
    pub fn parse(value: &str) -> Option<Self> {
        let rest = value.trim().strip_prefix("bytes")?.trim_start();
        let (range, total) = rest.split_once('/')?;
        let total = match total.trim() {
            "*" => None,
            size => Some(size.parse().ok()?),
        };
        let start = match range.trim() {
            "*" => None,
            range => {
                let (first, last) = range.split_once('-')?;
                let first: u64 = first.trim().parse().ok()?;
                let last: u64 = last.trim().parse().ok()?;
                if last < first {
                    return None;
                }
                Some(first)
            }
        };
        Some(Self { start, total })
    }
}

/// What the control file records about a partial download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    /// The URL as requested, before redirects: those often lead to signed, short-lived URLs.
    pub url: String,
    pub validator: Option<Validator>,
    pub size: Option<u64>,
}

/// First line of a control file, with the version of its format.
const MAGIC: &str = "dlr-control 1";

impl Control {
    /// Reads a control file; `None` if it is missing or unreadable.
    pub fn load(path: &Path) -> Option<Self> {
        Self::parse(&fs::read_to_string(path).ok()?)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        fs::write(path, self.to_text())
    }

    fn to_text(&self) -> String {
        let mut text = format!("{MAGIC}\nurl {}\n", self.url);
        match &self.validator {
            Some(Validator::ETag(etag)) => text.push_str(&format!("etag {etag}\n")),
            Some(Validator::LastModified(date)) => {
                text.push_str(&format!("last-modified {date}\n"));
            }
            None => {}
        }
        if let Some(size) = self.size {
            text.push_str(&format!("size {size}\n"));
        }
        text
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != MAGIC {
            return None;
        }
        let (mut url, mut validator, mut size) = (None, None, None);
        for line in lines {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            match key {
                "url" => url = Some(value.to_owned()),
                "etag" => validator = Some(Validator::ETag(value.to_owned())),
                "last-modified" => validator = Some(Validator::LastModified(value.to_owned())),
                "size" => size = Some(value.parse().ok()?),
                _ => {}
            }
        }
        Some(Self {
            url: url?,
            validator,
            size,
        })
    }
}

/// `<path>.part`: the data of a partial download.
pub fn part_path(path: &Path) -> PathBuf {
    with_suffix(path, ".part")
}

/// `<path>.dlr`: the control file of a partial download.
pub fn control_path(path: &Path) -> PathBuf {
    with_suffix(path, ".dlr")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Length of the partial download of `path`, if an earlier run left one whose control file
/// describes `current`: same URL, same validator, same size. Without a validator nothing can
/// prove the resource is unchanged, so nothing is resumed.
pub fn resumable_length(path: &Path, current: &Control) -> Option<u64> {
    current.validator.as_ref()?;
    if Control::load(&control_path(path))? != *current {
        return None;
    }
    let length = fs::metadata(part_path(path)).ok()?.len();
    let fits = current.size.is_none_or(|size| length <= size);
    (length > 0 && fits).then_some(length)
}

#[cfg(test)]
mod tests {
    use ureq::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(HeaderName, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    const DATE: &str = "Wed, 21 Oct 2015 07:28:00 GMT";

    #[test]
    fn validator_prefers_a_strong_etag() {
        let both = headers(&[(ETAG, "\"v1\""), (LAST_MODIFIED, DATE)]);
        assert_eq!(Validator::of(&both), Some(Validator::ETag("\"v1\"".into())));
        let weak = headers(&[(ETAG, "W/\"v1\""), (LAST_MODIFIED, DATE)]);
        assert_eq!(
            Validator::of(&weak),
            Some(Validator::LastModified(DATE.into()))
        );
        assert_eq!(Validator::of(&headers(&[(ETAG, "W/\"v1\"")])), None);
        assert_eq!(Validator::of(&HeaderMap::new()), None);
    }

    #[test]
    fn content_range_forms() {
        let range = |start, total| Some(ContentRange { start, total });
        assert_eq!(
            ContentRange::parse("bytes 100-199/1000"),
            range(Some(100), Some(1000))
        );
        assert_eq!(
            ContentRange::parse("bytes 100-199/*"),
            range(Some(100), None)
        );
        assert_eq!(ContentRange::parse("bytes */1000"), range(None, Some(1000)));
        assert_eq!(ContentRange::parse("bytes 200-100/1000"), None);
        assert_eq!(ContentRange::parse("items 1-2/3"), None);
        assert_eq!(ContentRange::parse("bytes 1-2"), None);
    }

    #[test]
    fn control_round_trip() {
        let controls = [
            Control {
                url: "https://example.org/a.iso".into(),
                validator: Some(Validator::ETag("\"abc def\"".into())),
                size: Some(42),
            },
            Control {
                url: "https://example.org/b".into(),
                validator: Some(Validator::LastModified(DATE.into())),
                size: None,
            },
        ];
        for control in controls {
            assert_eq!(Control::parse(&control.to_text()), Some(control));
        }
        assert_eq!(Control::parse("something else\nurl x\n"), None);
        assert_eq!(Control::parse(&format!("{MAGIC}\nsize 1\n")), None);
    }

    #[test]
    fn resumable_only_when_everything_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.iso");
        let control = Control {
            url: "https://example.org/a.iso".into(),
            validator: Some(Validator::ETag("\"v1\"".into())),
            size: Some(10),
        };
        assert_eq!(resumable_length(&path, &control), None);

        fs::write(part_path(&path), b"12345").unwrap();
        control.save(&control_path(&path)).unwrap();
        assert_eq!(resumable_length(&path, &control), Some(5));

        let changed = Control {
            validator: Some(Validator::ETag("\"v2\"".into())),
            ..control.clone()
        };
        assert_eq!(resumable_length(&path, &changed), None);
        let without_validator = Control {
            validator: None,
            ..control.clone()
        };
        assert_eq!(resumable_length(&path, &without_validator), None);

        fs::write(part_path(&path), b"0123456789AB").unwrap();
        assert_eq!(
            resumable_length(&path, &control),
            None,
            "longer than the resource"
        );
    }

    #[test]
    fn partial_files_sit_next_to_the_target() {
        let path = Path::new("dir/a.iso");
        assert_eq!(part_path(path), PathBuf::from("dir/a.iso.part"));
        assert_eq!(control_path(path), PathBuf::from("dir/a.iso.dlr"));
    }
}
