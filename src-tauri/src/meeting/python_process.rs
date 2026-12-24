//! Background process policy shared by every local Python worker.

use std::path::Path;
use std::process::Command;

/// Keep Python workers non-interactive while preserving their progress/log pipes.
pub(super) fn python_command(executable: &Path) -> Command {
    crate::process::background_command(executable)
}

#[cfg(test)]
mod tests;
