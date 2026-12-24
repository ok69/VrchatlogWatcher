use std::process::Command;

use url::Url;

/// Splits a command line into program + arguments, honoring `"double quotes"`
/// and `'single quotes'` so paths with spaces and extra flags both work.
/// Returns `None` if quotes are unbalanced.
pub(crate) fn split_command(cmd: &str) -> Option<(String, Vec<String>)> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;

    for c in cmd.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_token = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_token {
                    parts.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        parts.push(cur);
    }
    let mut iter = parts.into_iter();
    let program = iter.next()?;
    Some((program, iter.collect()))
}

/// Launches `target_url` safely without invoking a shell.
///
/// Only `http://` and `https://` URLs are permitted.
/// `browser_command` may be a bare exe path, a quoted path with spaces, or a
/// command with arguments (e.g. `"C:\...\chrome.exe" --profile-directory=Default`).
pub fn open_url(browser_command: &str, target_url: &str) -> Result<(), String> {
    let parsed = Url::parse(target_url).map_err(|e| format!("Invalid URL '{target_url}': {e}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "Refusing to launch non-HTTP(S) scheme '{}'",
            parsed.scheme()
        ));
    }

    let custom_cmd = browser_command.trim();
    if custom_cmd.is_empty() {
        open::that_detached(parsed.as_str())
            .map_err(|e| format!("Failed to open URL with OS default browser: {e}"))?;
    } else {
        let (program, args) = split_command(custom_cmd).ok_or_else(|| {
            format!("Unbalanced quotes in browser_command '{custom_cmd}'")
        })?;
        Command::new(program)
            .args(args)
            .arg(parsed.as_str())
            .spawn()
            .map_err(|e| format!("Failed to spawn browser '{custom_cmd}': {e}"))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_paths_and_flags() {
        assert_eq!(
            split_command(r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory=Default"#),
            Some((
                r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
                vec!["--profile-directory=Default".to_string()]
            ))
        );
        assert_eq!(
            split_command("chrome.exe --new-window"),
            Some((
                "chrome.exe".to_string(),
                vec!["--new-window".to_string()]
            ))
        );
        assert_eq!(
            split_command("'C:/Tools/My Browser.exe'"),
            Some((
                "C:/Tools/My Browser.exe".to_string(),
                Vec::new()
            ))
        );
        assert_eq!(split_command(""), None);
        assert_eq!(split_command(r#""C:\unclosed.exe"#), None);
    }
}
