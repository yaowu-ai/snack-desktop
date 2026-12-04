// The desktop executable is launched as a GUI application in every build
// mode. Debug logging goes to the app log instead of opening a console window.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    snack_desktop_lib::run()
}
