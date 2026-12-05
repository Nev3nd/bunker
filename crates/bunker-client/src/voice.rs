use std::sync::{Arc, atomic::Ordering::Relaxed};

use anyhow::{Result, ensure};
use bunker_audio::{Controls, Decoder, Devices, Encoder, FRAME_TIME, next_frame};
use bunker_network::{Options, Session, Status};
use bytes::Bytes;
use tokio::{
    sync::watch,
    time::{MissedTickBehavior, interval},
};
use tokio_util::sync::CancellationToken;

pub struct Call {
    pub state: watch::Receiver<Status>,
    pub controls: Arc<Controls>,
    cancel: CancellationToken,
}

impl Call {
    pub fn spawn(
        runtime: &tokio::runtime::Runtime,
        options: Options,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let controls = Arc::new(Controls::default());
        controls.muted.store(true, Relaxed);
        let remote_controls = controls.clone();
        let (updates, state) = watch::channel(Status::default());
        let runtime = runtime.handle().clone();
        std::thread::Builder::new()
            .name("bunker-voice".into())
            .spawn(move || {
                let result = runtime.block_on(run(options, &updates, &wake, remote_controls, stop));
                if let Err(error) = result {
                    updates.send_modify(|status| {
                        status.connected = None;
                        status.error = Some(error.to_string());
                    });
                    wake();
                }
            })?;
        Ok(Self {
            state,
            controls,
            cancel,
        })
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn run(
    options: Options,
    updates: &watch::Sender<Status>,
    wake: &impl Fn(),
    controls: Arc<Controls>,
    stop: CancellationToken,
) -> Result<()> {
    let mut devices = Devices::start(controls.clone())?;
    if stop.is_cancelled() {
        return Ok(());
    }
    let mut session = Session::spawn(options, || {});
    let mut encoder = Encoder::new()?;
    let mut decoder = Decoder::new()?;
    let mut active_peer = None;
    let mut data = [0; 1275];
    let mut ticker = interval(FRAME_TIME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            changed = session.status.changed() => {
                changed?;
                let state = session.status.borrow_and_update().clone();
                let failed = state.error.is_some();
                updates.send_replace(state);
                wake();
                if failed { return Ok(()) }
            }
            _ = ticker.tick() => {
                ensure!(!controls.device_error.load(Relaxed), "An audio device stopped. Rejoin to reopen the default devices.");
                let mut pcm = next_frame(&mut devices.capture);
                if controls.muted.load(Relaxed) { pcm.fill(0.0) }
                if session.status.borrow().connected.is_some()
                    && let Ok(permit) = session.transmit.try_reserve()
                {
                    let count = encoder.encode(&pcm, &mut data)?;
                    permit.send(Bytes::copy_from_slice(&data[..count]));
                }
            }
            Some(packet) = session.received.recv() => {
                if active_peer != Some(packet.peer) {
                    active_peer = Some(packet.peer);
                    decoder = Decoder::new()?;
                }
                // Drop invalid encodings and bound latency by discarding frames when playback is full.
                let _ = decoder.receive(packet.sequence, &packet.data, |pcm| {
                    if devices.playback.slots() >= pcm.len() {
                        for sample in pcm {
                            let _ = devices.playback.push(*sample);
                        }
                    }
                });
            }
        }
    }
}
