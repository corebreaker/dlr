//! URL lists: one URL per line, read from a file or from stdin.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result};

/// Reads the URLs listed in `path`, or in stdin for `-`. Blank lines and lines starting with `#`
/// are skipped.
pub fn read(path: &Path) -> Result<Vec<String>> {
    let text = if path.as_os_str() == "-" {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .context("cannot read URLs from stdin")?;
        text
    } else {
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?
    };
    Ok(parse(&text))
}

fn parse(text: &str) -> Vec<String> {
    // Editors on Windows may start the file with a byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_blank_lines_and_comments() {
        let text = "\u{feff}https://a.example/1\r\n\n  # mirror\n  b.example/2  \n#c.example/3\n";
        assert_eq!(parse(text), ["https://a.example/1", "b.example/2"]);
    }
}
