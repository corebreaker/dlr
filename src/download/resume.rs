//! What resuming needs: validators that tell whether a resource changed, `Content-Range`
//! parsing, and the control file kept next to a partial download.
//!
//! The control file `<name>.dlr` records which resource `<name>.part` holds: its URL, its
//! validator and its size. A later run resumes only if all three still match. Two formats exist:
//!
//! - version 1, over one connection: the `.part` file holds the start of the resource, and its
//!   length is the progress;
//! - version 2, over several connections: the `.part` file has the full size from the start, and
//!   `done FIRST-LAST` lines list the byte ranges it holds, bounds included.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ureq::http::header::{ETAG, LAST_MODIFIED};
use ureq::http::{HeaderMap, HeaderName};

use super::ranges::RangeSet;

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

/// The resource a partial download holds, as the server described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    /// The URL as requested, before redirects: those often lead to signed, short-lived URLs.
    pub url: String,
    pub validator: Option<Validator>,
    pub size: Option<u64>,
}

/// What the control file records about a partial download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub resource: Resource,
    /// The ranges on disk, over several connections (version 2); `None` over one connection
    /// (version 1), where the length of the `.part` file is the progress.
    pub done: Option<RangeSet>,
}

/// First line of a control file, with the version of its format.
const MAGIC_SEQUENTIAL: &str = "dlr-control 1";
const MAGIC_SEGMENTED: &str = "dlr-control 2";

impl Control {
    /// Reads a control file; `None` if it is missing or unreadable.
    pub fn load(path: &Path) -> Option<Self> {
        Self::parse(&fs::read_to_string(path).ok()?)
    }

    /// Writes the control file aside, then renames it over the previous one: whatever happens,
    /// one of them is there whole.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let temporary = with_suffix(path, ".tmp");
        fs::write(&temporary, self.to_text())?;
        fs::rename(&temporary, path)
    }

    fn to_text(&self) -> String {
        let magic = match self.done {
            Some(_) => MAGIC_SEGMENTED,
            None => MAGIC_SEQUENTIAL,
        };
        let Resource {
            url,
            validator,
            size,
        } = &self.resource;
        let mut text = format!("{magic}\nurl {url}\n");
        match validator {
            Some(Validator::ETag(etag)) => text.push_str(&format!("etag {etag}\n")),
            Some(Validator::LastModified(date)) => {
                text.push_str(&format!("last-modified {date}\n"));
            }
            None => {}
        }
        if let Some(size) = size {
            text.push_str(&format!("size {size}\n"));
        }
        for (start, end) in self.done.iter().flat_map(RangeSet::iter) {
            text.push_str(&format!("done {start}-{}\n", end - 1));
        }
        text
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let mut done = match lines.next()? {
            MAGIC_SEQUENTIAL => None,
            MAGIC_SEGMENTED => Some(RangeSet::default()),
            _ => return None,
        };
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
                "done" => {
                    let (first, last) = value.split_once('-')?;
                    let first: u64 = first.parse().ok()?;
                    let end = last.parse::<u64>().ok()?.checked_add(1)?;
                    if end <= first {
                        return None;
                    }
                    done.as_mut()?.insert(first, end);
                }
                _ => {}
            }
        }
        let resource = Resource {
            url: url?,
            validator,
            size,
        };
        Some(Self { resource, done })
    }
}

/// What an earlier run left that this run can resume.
#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    /// `<path>.part` holds the start of the resource: this many bytes.
    Sequential(u64),
    /// `<path>.part` has the size of the resource and holds these ranges of it.
    Segmented(RangeSet),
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

/// What an earlier run left of the download of `path`, if its control file describes `current`:
/// same URL, same validator, same size. Without a validator nothing can prove the resource is
/// unchanged, so nothing is resumed.
pub fn previous(path: &Path, current: &Resource) -> Option<Progress> {
    current.validator.as_ref()?;
    let control = Control::load(&control_path(path))?;
    if control.resource != *current {
        return None;
    }
    let length = fs::metadata(part_path(path)).ok()?.len();
    match control.done {
        None => {
            let fits = current.size.is_none_or(|size| length <= size);
            (length > 0 && fits).then_some(Progress::Sequential(length))
        }
        Some(done) => {
            // The `.part` file got its full size before any range was written.
            let size = current.size?;
            let fits = done.iter().all(|(_, end)| end <= size);
            (length == size && fits && !done.is_empty()).then_some(Progress::Segmented(done))
        }
    }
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

    fn resource(etag: &str, size: Option<u64>) -> Resource {
        Resource {
            url: "https://example.org/a.iso".into(),
            validator: Some(Validator::ETag(etag.into())),
            size,
        }
    }

    #[test]
    fn control_round_trip() {
        let mut done = RangeSet::from_range(0, 10);
        done.insert(20, 42);
        let controls = [
            Control {
                resource: resource("\"abc def\"", Some(42)),
                done: None,
            },
            Control {
                resource: Resource {
                    url: "https://example.org/b".into(),
                    validator: Some(Validator::LastModified(DATE.into())),
                    size: None,
                },
                done: None,
            },
            Control {
                resource: resource("\"v1\"", Some(42)),
                done: Some(done),
            },
            Control {
                resource: resource("\"v1\"", Some(42)),
                done: Some(RangeSet::default()),
            },
        ];
        for control in controls {
            assert_eq!(Control::parse(&control.to_text()), Some(control));
        }
        assert_eq!(Control::parse("something else\nurl x\n"), None);
        assert_eq!(
            Control::parse(&format!("{MAGIC_SEQUENTIAL}\nsize 1\n")),
            None
        );
    }

    #[test]
    fn segmented_control_lists_inclusive_ranges() {
        let control = Control {
            resource: resource("\"v1\"", Some(100)),
            done: Some(RangeSet::from_range(10, 20)),
        };
        let text = control.to_text();
        assert!(text.starts_with("dlr-control 2\n"), "{text}");
        assert!(text.ends_with("size 100\ndone 10-19\n"), "{text}");
        let broken = format!("{MAGIC_SEGMENTED}\nurl x\ndone 20-10\n");
        assert_eq!(Control::parse(&broken), None);
        let version_1 = format!("{MAGIC_SEQUENTIAL}\nurl x\ndone 0-10\n");
        assert_eq!(
            Control::parse(&version_1),
            None,
            "ranges belong to version 2"
        );
    }

    #[test]
    fn resumable_only_when_everything_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.iso");
        let current = resource("\"v1\"", Some(10));
        let control = Control {
            resource: current.clone(),
            done: None,
        };
        assert_eq!(previous(&path, &current), None);

        fs::write(part_path(&path), b"12345").unwrap();
        control.save(&control_path(&path)).unwrap();
        assert_eq!(previous(&path, &current), Some(Progress::Sequential(5)));

        let changed = resource("\"v2\"", Some(10));
        assert_eq!(previous(&path, &changed), None);
        let without_validator = Resource {
            validator: None,
            ..current.clone()
        };
        assert_eq!(previous(&path, &without_validator), None);

        fs::write(part_path(&path), b"0123456789AB").unwrap();
        assert_eq!(previous(&path, &current), None, "longer than the resource");
    }

    #[test]
    fn segmented_progress_needs_a_part_file_of_the_full_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.iso");
        let current = resource("\"v1\"", Some(10));
        let done = RangeSet::from_range(2, 5);
        let control = Control {
            resource: current.clone(),
            done: Some(done.clone()),
        };
        control.save(&control_path(&path)).unwrap();
        fs::write(part_path(&path), b"12345").unwrap();
        assert_eq!(previous(&path, &current), None, "not preallocated");

        fs::write(part_path(&path), b"0123456789").unwrap();
        assert_eq!(previous(&path, &current), Some(Progress::Segmented(done)));

        let nothing = Control {
            resource: current.clone(),
            done: Some(RangeSet::default()),
        };
        nothing.save(&control_path(&path)).unwrap();
        assert_eq!(previous(&path, &current), None, "nothing to resume");
    }

    #[test]
    fn partial_files_sit_next_to_the_target() {
        let path = Path::new("dir/a.iso");
        assert_eq!(part_path(path), PathBuf::from("dir/a.iso.part"));
        assert_eq!(control_path(path), PathBuf::from("dir/a.iso.dlr"));
    }
}
