//! Shared child-process construction policy for desktop workers and helpers.
//!
//! On Windows, child processes default to `CREATE_NO_WINDOW` so background
//! workers and system helpers never flash a console window. Callers that
//! genuinely need an interactive console should construct `std::process::Command`
//! explicitly with a comment explaining why.

use std::ffi::OsStr;
use std::process::{Command, Stdio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Build a `Command` that suppresses console windows on Windows by default.
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    hide_window(&mut cmd);
    cmd
}

/// Build a non-interactive background `Command` (null stdin + no Windows console).
pub(crate) fn background_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = command(program);
    cmd.stdin(Stdio::null());
    cmd
}

/// Apply the Windows `CREATE_NO_WINDOW` policy to an existing `Command`.
pub(crate) fn hide_window(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::process::{Output, Stdio};
    use std::time::{Duration, Instant};

    use super::{background_command, command};

    const PROBE_MODE: &str = "SNACK_PROCESS_COMMAND_TEST_MODE";
    const PROBE_TEST: &str = "process::tests::windowless_command_probe";

    #[test]
    fn command_runs_without_console_window() {
        let output = run_probe("command");
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout).unwrap().contains("ok"));
    }

    #[test]
    fn background_command_detaches_stdin_without_console_window() {
        let output = run_probe("background");
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout).unwrap().contains("ok"));
    }

    #[test]
    fn windowless_command_probe() {
        let Ok(mode) = std::env::var(PROBE_MODE) else {
            return;
        };
        #[cfg(windows)]
        assert!(
            unsafe { windows::Win32::System::Console::GetConsoleWindow() }
                .0
                .is_null()
        );
        if mode == "background" {
            let mut input = Vec::new();
            assert_eq!(std::io::stdin().read_to_end(&mut input).unwrap(), 0);
        }
        println!("ok");
    }

    fn run_probe(mode: &str) -> Output {
        let exe = std::env::current_exe().unwrap();
        let mut cmd = if mode == "background" {
            background_command(&exe)
        } else {
            command(&exe)
        };
        cmd.args(["--exact", PROBE_TEST, "--nocapture"])
            .env(PROBE_MODE, mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().ok();
                child.wait().ok();
                panic!("windowless command probe timed out");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }
}
