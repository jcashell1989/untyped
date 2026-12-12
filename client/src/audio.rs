use crate::wav;

pub struct CapturedAudio {
    pub wav_bytes: Vec<u8>,
    pub input_device: Option<String>,
}

#[cfg(target_os = "macos")]
mod imp {
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;

    use super::{wav, CapturedAudio};

    pub struct Recorder {
        stop_tx: mpsc::Sender<()>,
        handle: JoinHandle<Result<CapturedAudio, String>>,
    }

    impl Recorder {
        pub fn start() -> Result<Self, String> {
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();

            // Keep cpal::Stream (!Send + !Sync) owned strictly on this dedicated capture thread.
            let handle = thread::spawn(move || -> Result<CapturedAudio, String> {
                let host = cpal::default_host();
                let device = match host.default_input_device() {
                    Some(dev) => dev,
                    None => {
                        let msg = "no default microphone input device found".to_string();
                        let _ = ready_tx.send(Err(msg.clone()));
                        return Err(msg);
                    }
                };
                let input_device = device.name().ok();
                let supported = match device.default_input_config() {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        let msg = format!("failed reading default input config: {err}");
                        let _ = ready_tx.send(Err(msg.clone()));
                        return Err(msg);
                    }
                };

                let channels = supported.channels() as usize;
                let sample_rate = supported.sample_rate().0;
                let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(
                    (sample_rate as usize) * channels * 10,
                )));
                let samples_cb = Arc::clone(&samples);

                let err_fn = |err| {
                    eprintln!("audio input stream error: {err}");
                };

                let stream_res = match supported.sample_format() {
                    SampleFormat::F32 => device.build_input_stream(
                        &supported.into(),
                        move |data: &[f32], _| {
                            if let Ok(mut guard) = samples_cb.lock() {
                                guard.extend_from_slice(data);
                            }
                        },
                        err_fn,
                        None,
                    ),
                    SampleFormat::I16 => device.build_input_stream(
                        &supported.into(),
                        move |data: &[i16], _| {
                            if let Ok(mut guard) = samples_cb.lock() {
                                guard.extend(data.iter().map(|&s| (s as f32) / 32768.0));
                            }
                        },
                        err_fn,
                        None,
                    ),
                    SampleFormat::U16 => device.build_input_stream(
                        &supported.into(),
                        move |data: &[u16], _| {
                            if let Ok(mut guard) = samples_cb.lock() {
                                guard.extend(
                                    data.iter()
                                        .map(|&s| ((s as f32) - 32768.0) / 32768.0),
                                );
                            }
                        },
                        err_fn,
                        None,
                    ),
                    other => {
                        let msg = format!("unsupported microphone sample format: {other:?}");
                        let _ = ready_tx.send(Err(msg.clone()));
                        return Err(msg);
                    }
                };

                let stream = match stream_res {
                    Ok(s) => s,
                    Err(err) => {
                        let msg = format!("failed opening CoreAudio input stream: {err}");
                        let _ = ready_tx.send(Err(msg.clone()));
                        return Err(msg);
                    }
                };

                if let Err(err) = stream.play() {
                    let msg = format!("failed starting CoreAudio input stream: {err}");
                    let _ = ready_tx.send(Err(msg.clone()));
                    return Err(msg);
                }

                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv();
                drop(stream);

                let raw = samples
                    .lock()
                    .map_err(|_| "audio buffer lock poisoned".to_string())?
                    .clone();
                let pcm = wav::resample_f32_to_pcm16_16k(&raw, channels, sample_rate);
                let wav_bytes =
                    wav::encode_pcm16_samples_as_wav(&pcm, wav::TARGET_SAMPLE_RATE);
                Ok(CapturedAudio {
                    wav_bytes,
                    input_device,
                })
            });

            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self { stop_tx, handle }),
                Ok(Err(err)) => {
                    let _ = handle.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = handle.join();
                    Err("audio capture thread exited unexpectedly".to_string())
                }
            }
        }

        pub fn stop(self) -> Result<CapturedAudio, String> {
            let _ = self.stop_tx.send(());
            self.handle
                .join()
                .map_err(|_| "audio capture thread panicked".to_string())?
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io::Read;
    use std::process::{Child, Command, Stdio};
    use std::thread::{self, JoinHandle};

    use super::{wav, CapturedAudio};

    pub struct Recorder {
        child: Child,
        reader: JoinHandle<Vec<u8>>,
    }

    impl Recorder {
        pub fn start() -> Result<Self, String> {
            let mut child = Command::new("pw-record")
                .args([
                    "--format=s16",
                    "--rate=16000",
                    "--channels=1",
                    "-",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .or_else(|_| {
                    Command::new("arecord")
                        .args([
                            "-q",
                            "-f",
                            "S16_LE",
                            "-r",
                            "16000",
                            "-c",
                            "1",
                            "-t",
                            "raw",
                            "-",
                        ])
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                })
                .map_err(|err| {
                    format!("failed starting PipeWire (pw-record) or ALSA (arecord) capture: {err}")
                })?;

            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "recorder stdout unavailable".to_string())?;
            let reader = thread::spawn(move || {
                let mut pcm = Vec::with_capacity(16_000 * 2 * 10);
                let _ = stdout.read_to_end(&mut pcm);
                pcm
            });

            Ok(Self { child, reader })
        }

        pub fn stop(mut self) -> Result<CapturedAudio, String> {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill")
                .args(["-INT", &pid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();

            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        thread::sleep(std::time::Duration::from_millis(15));
                    }
                    _ => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        break;
                    }
                }
            }

            let pcm = self
                .reader
                .join()
                .map_err(|_| "audio reader thread panicked".to_string())?;
            Ok(CapturedAudio {
                wav_bytes: wav::normalize_pcm16_or_wav(&pcm, wav::TARGET_SAMPLE_RATE),
                input_device: None,
            })
        }
    }
}

pub use imp::Recorder;

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Recorder>();
};
