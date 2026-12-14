use std::process::Command;

use url::Url;

/// Launches `target_url` safely without invoking a shell.
///
/// Only `http://` and `https://` URLs are permitted.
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
        Command::new(custom_cmd)
            .arg(parsed.as_str())
            .spawn()
            .map_err(|e| format!("Failed to spawn browser '{custom_cmd}': {e}"))?;
    }

    Ok(())
}
