//! Opening a file in the editor git would use, inside a repository or outside one.

use super::run::Git;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

/// Opens `path` in the editor git would use (GIT_EDITOR, core.editor, VISUAL, EDITOR).
/// Works outside a repository too, with the user's global git settings.
pub fn edit_file(path: &Path) -> Result<()> {
    let editor = Git::anywhere(&["var", "GIT_EDITOR"]).stdout()?;
    let editor = String::from_utf8_lossy(&editor).trim().to_owned();
    // Launched the way git does it, so editors configured with arguments work.
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg(&editor)
        .arg(path)
        .status()
        .with_context(|| format!("failed to start editor `{editor}`"))?;
    if !status.success() {
        bail!("editor `{editor}` exited with {status}");
    }
    Ok(())
}
