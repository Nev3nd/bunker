use anyhow::{Result, bail};

use crate::Capture;

pub struct Grant {}

pub async fn request() -> Result<Grant> {
    bail!("Screen capture on this platform arrives with the Windows Graphics Capture slice")
}

pub fn start(_grant: Grant) -> Result<Capture> {
    bail!("Screen capture on this platform arrives with the Windows Graphics Capture slice")
}
