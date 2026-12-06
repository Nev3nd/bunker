use anyhow::{Result, bail};

use crate::{Capture, SystemAudio};

pub struct Grant {}

impl Grant {
    pub fn description(&self) -> String {
        "unsupported platform".to_owned()
    }
}

pub async fn request() -> Result<Grant> {
    bail!("Screen capture on this platform arrives with the Windows Graphics Capture slice")
}

pub fn start(_grant: Grant) -> Result<Capture> {
    bail!("Screen capture on this platform arrives with the Windows Graphics Capture slice")
}

pub fn start_system_audio(_output: Option<&str>) -> Result<SystemAudio> {
    bail!("System sound capture on this platform arrives with the WASAPI loopback slice")
}
