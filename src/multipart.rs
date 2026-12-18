//! `multipart/form-data` bodies, for `--form` (RFC 7578).
//!
//! The body is streamed: files are read as they are sent. Its length is known in advance all the
//! same, for `Content-Length` and the progress bar.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::mem;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

/// A `--form` value: `name=value`, or `name=@FILE[;type=MIME][;filename=NAME]` for a file.
#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    Text {
        name: String,
        value: String,
    },
    File {
        name: String,
        path: PathBuf,
        /// The name the server is told.
        filename: String,
        content_type: String,
    },
}

impl Field {
    pub fn parse(text: &str) -> Result<Self, String> {
        let (name, value) = text
            .split_once('=')
            .ok_or_else(|| format!("`{text}` is not of the form name=value"))?;
        if name.is_empty() {
            return Err(format!("`{text}` has no field name"));
        }
        let Some(file) = value.strip_prefix('@') else {
            return Ok(Self::Text {
                name: name.to_owned(),
                value: value.to_owned(),
            });
        };
        let mut parameters = file.split(';');
        let path = parameters.next().unwrap_or_default();
        if path.is_empty() {
            return Err(format!("`{text}` names no file after @"));
        }
        if path == "-" {
            return Err("--form cannot send stdin: save it to a file first".to_owned());
        }
        let path = PathBuf::from(path);
        let mut filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut content_type = guess(&path).to_owned();
        for parameter in parameters {
            match parameter.split_once('=') {
                Some(("type", value)) if !value.is_empty() => content_type = value.to_owned(),
                Some(("filename", value)) => filename = value.to_owned(),
                _ => {
                    return Err(format!(
                        "unknown `{parameter}` in `{text}`: only type= and filename= may follow \
                         the file"
                    ));
                }
            }
        }
        if content_type.chars().any(char::is_control) {
            return Err(format!("the type in `{text}` holds control characters"));
        }
        Ok(Self::File {
            name: name.to_owned(),
            path,
            filename,
            content_type,
        })
    }
}

/// A form to send.
pub struct Form {
    fields: Vec<Field>,
    boundary: String,
}

impl Form {
    /// The form of `fields`, under a random boundary, which no content can match by chance. Checks
    /// that the files can be read.
    pub fn new(fields: Vec<Field>) -> Result<Self> {
        for field in &fields {
            if let Field::File { path, .. } = field {
                let metadata = fs::metadata(path)
                    .with_context(|| format!("cannot read {}", path.display()))?;
                if metadata.is_dir() {
                    bail!("{} is a directory", path.display());
                }
            }
        }
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|err| anyhow!("cannot draw the boundary of the form: {err}"))?;
        let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self::with_boundary(fields, format!("dlr-{hex}")))
    }

    fn with_boundary(fields: Vec<Field>, boundary: String) -> Self {
        Self { fields, boundary }
    }

    /// The value of `Content-Type`, which tells the boundary.
    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    /// Opens the files, and returns the body with its length.
    pub fn open(&self) -> io::Result<(Body, u64)> {
        let mut pieces: VecDeque<Box<dyn Read + Send>> = VecDeque::new();
        let mut length = 0;
        // Text waiting to be sent before the next file.
        let mut text = Vec::new();
        for field in &self.fields {
            text.extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
            match field {
                Field::Text { name, value } => {
                    let name = quote(name);
                    text.extend_from_slice(
                        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                            .as_bytes(),
                    );
                    text.extend_from_slice(value.as_bytes());
                }
                Field::File {
                    name,
                    path,
                    filename,
                    content_type,
                } => {
                    let unreadable = |err: io::Error| {
                        io::Error::new(err.kind(), format!("cannot read {}: {err}", path.display()))
                    };
                    let file = File::open(path).map_err(unreadable)?;
                    let size = file.metadata().map_err(unreadable)?.len();
                    let (name, filename) = (quote(name), quote(filename));
                    text.extend_from_slice(
                        format!(
                            "Content-Disposition: form-data; name=\"{name}\"; \
                             filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
                        )
                        .as_bytes(),
                    );
                    length += text.len() as u64 + size;
                    pieces.push_back(Box::new(Cursor::new(mem::take(&mut text))));
                    // `take`: a file that grows meanwhile cannot overflow the announced length.
                    pieces.push_back(Box::new(file.take(size)));
                }
            }
            text.extend_from_slice(b"\r\n");
        }
        text.extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        length += text.len() as u64;
        pieces.push_back(Box::new(Cursor::new(text)));
        Ok((Body { pieces }, length))
    }
}

/// The body of a form: its pieces, read one after the other.
pub struct Body {
    pieces: VecDeque<Box<dyn Read + Send>>,
}

impl Read for Body {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while let Some(piece) = self.pieces.front_mut() {
            let read = piece.read(buffer)?;
            if read > 0 || buffer.is_empty() {
                return Ok(read);
            }
            self.pieces.pop_front();
        }
        Ok(0)
    }
}

/// A name inside the quotes of `Content-Disposition`, escaped as browsers do.
fn quote(name: &str) -> String {
    name.replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// The type of a file, from its extension.
fn guess(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("txt") => "text/plain",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("csv") => "text/csv",
        Some("js") => "text/javascript",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz") => "application/gzip",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("mp3") => "audio/mpeg",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn file(name: &str, path: &str, filename: &str, content_type: &str) -> Field {
        Field::File {
            name: name.to_owned(),
            path: PathBuf::from(path),
            filename: filename.to_owned(),
            content_type: content_type.to_owned(),
        }
    }

    #[test]
    fn parses_text_and_files() {
        assert_eq!(
            Field::parse("q=a=b;c"),
            Ok(Field::Text {
                name: "q".to_owned(),
                value: "a=b;c".to_owned(),
            })
        );
        assert_eq!(
            Field::parse("doc=@dir/notes.TXT"),
            Ok(file("doc", "dir/notes.TXT", "notes.TXT", "text/plain"))
        );
        assert_eq!(
            Field::parse("raw=@data;filename=x.bin;type=application/x-thing"),
            Ok(file("raw", "data", "x.bin", "application/x-thing"))
        );
    }

    #[test]
    fn rejects_malformed_fields() {
        for (text, expected) in [
            ("novalue", "name=value"),
            ("=value", "no field name"),
            ("f=@", "no file"),
            ("f=@-", "stdin"),
            ("f=@a;size=3", "only type= and filename="),
        ] {
            let err = Field::parse(text).unwrap_err();
            assert!(err.contains(expected), "{text}: {err}");
        }
    }

    #[test]
    fn encodes_fields_with_the_announced_length() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("a.bin");
        fs::write(&path, b"\x00\x01\r\n").unwrap();
        let fields = vec![
            Field::Text {
                name: "say \"hi\"".to_owned(),
                value: "h\u{e9}llo".to_owned(),
            },
            file(
                "f",
                path.to_str().unwrap(),
                "a.bin",
                "application/octet-stream",
            ),
        ];
        let form = Form::with_boundary(fields, "XYZ".to_owned());
        assert_eq!(form.content_type(), "multipart/form-data; boundary=XYZ");
        let (mut body, length) = form.open().unwrap();
        let mut sent = Vec::new();
        body.read_to_end(&mut sent).unwrap();
        let expected = "--XYZ\r\n\
            Content-Disposition: form-data; name=\"say %22hi%22\"\r\n\r\n\
            h\u{e9}llo\r\n\
            --XYZ\r\n\
            Content-Disposition: form-data; name=\"f\"; filename=\"a.bin\"\r\n\
            Content-Type: application/octet-stream\r\n\r\n\
            \x00\x01\r\n\r\n\
            --XYZ--\r\n";
        assert_eq!(String::from_utf8(sent.clone()).unwrap(), expected);
        assert_eq!(length, sent.len() as u64);
    }

    #[test]
    fn draws_a_new_boundary_each_time() {
        let first = Form::new(Vec::new()).unwrap();
        let second = Form::new(Vec::new()).unwrap();
        assert_ne!(first.boundary, second.boundary);
        assert_eq!(first.boundary.len(), "dlr-".len() + 32);
    }

    #[test]
    fn checks_the_files_first() {
        let fields = vec![file("f", "no/such/file", "file", "text/plain")];
        let err = Form::new(fields).err().unwrap();
        assert!(
            format!("{err:#}").contains("cannot read no/such/file"),
            "{err:#}"
        );
    }
}
