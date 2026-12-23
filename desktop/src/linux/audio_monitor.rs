//! Linux: PipeWire moves a playing stream to a new default device by itself, so there is
//! nothing to watch.
use std::sync::Weak;

use crate::player::Player;

pub struct AudioMonitor;

impl AudioMonitor {
    pub fn start(_player: Weak<Player>) -> Result<Self, std::convert::Infallible> {
        Ok(Self)
    }
}
