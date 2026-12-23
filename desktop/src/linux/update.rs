//! Linux: at-update installs only on Windows, so there is no hand-off yet.
pub fn run(_args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    Err("shows can't update itself on Linux yet".into())
}

pub fn player_opened() {}
