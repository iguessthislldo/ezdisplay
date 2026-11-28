//! Linux display client for ezdisplay.
//!
//! Connects to an `ezd-host` over TCP (typically via `adb forward`), decodes the
//! video stream with FFmpeg and renders it fullscreen using SDL2. Touch events on
//! the SDL2 window are sent back to the host.

use anyhow::{Context, Result};
use clap::Parser;
use ezd_client_core::{
    ClientConfig, ClientEnd, ClientHandle, ClientHandler, Flow, HandlerResult, now_us, run_client,
};
use ezd_ffmpeg::{DecodedFrame, Decoder};
use ezd_link::Link;
use ezd_proto::{
    AudioConfig, AudioPacket, AudioVolume, ClientCaps, Codec, CursorShape, CursorState,
    DecoderCaps, DisplayInfo, Message, StreamConfig, StreamReport, TouchContact, TouchFrame,
    VideoFrame, normalize,
};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(version, about = "Linux display client for ezdisplay")]
struct Args {
    /// Host address (use `adb forward tcp:27183 tcp:27183` first)
    #[arg(long, default_value = "127.0.0.1:27183")]
    connect: String,

    /// Display width to report to the host
    #[arg(long)]
    width: Option<u32>,

    /// Display height to report to the host
    #[arg(long)]
    height: Option<u32>,

    /// Connection timeout in seconds
    #[arg(long, default_value_t = 30)]
    connect_timeout: u64,

    /// Start in windowed mode instead of fullscreen
    #[arg(long)]
    windowed: bool,
}

/// A decoded frame ready for the render thread.
struct RenderFrame {
    width: u32,
    height: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl From<DecodedFrame> for RenderFrame {
    fn from(f: DecodedFrame) -> Self {
        RenderFrame {
            width: f.width,
            height: f.height,
            y: f.y,
            u: f.u,
            v: f.v,
        }
    }
}

/// Handler that decodes frames and sends them to the render thread.
struct Handler {
    handle: ClientHandle,
    decoder: Option<Decoder>,
    frame_tx: mpsc::SyncSender<RenderFrame>,
    frames_decoded: u64,
    all_decode: Vec<u32>,
}

fn boxed(e: ezd_ffmpeg::FfmpegError) -> ezd_client_core::HandlerError {
    Box::new(e)
}

impl ClientHandler for Handler {
    fn on_stream_config(&mut self, cfg: &StreamConfig) -> HandlerResult {
        tracing::info!(
            width = cfg.width,
            height = cfg.height,
            refresh_mhz = cfg.refresh_mhz,
            codec = ?cfg.codec,
            bitrate_kbps = cfg.bitrate_kbps,
            encoder = %cfg.encoder_name,
            "stream configured"
        );
        self.decoder = Some(Decoder::new(cfg.codec).map_err(|e| boxed(e))?);
        Ok(Flow::Continue)
    }

    fn on_stream_report(&mut self, report: &StreamReport) {
        tracing::debug!(?report, "host stream report");
    }

    fn on_audio_config(&mut self, _cfg: &AudioConfig) {}
    fn on_audio_volume(&mut self, _volume: AudioVolume) {}
    fn on_audio_packet(&mut self, _pkt: AudioPacket) {}

    fn on_codec_config(&mut self, v: VideoFrame) -> HandlerResult {
        if let Some(d) = self.decoder.as_mut() {
            d.push_config(&v.data).map_err(|e| boxed(e))?;
        }
        Ok(Flow::Continue)
    }

    fn on_video_frame(&mut self, v: VideoFrame, _received_us: u64) -> HandlerResult {
        let decoder = self
            .decoder
            .as_mut()
            .expect("decoder created on StreamConfig");
        let t = std::time::Instant::now();
        match decoder.decode(&v.data, v.frame_id as i64) {
            Ok(pics) => {
                let done = now_us();
                let dus = t.elapsed().as_micros() as u32;
                for pic in pics {
                    self.frames_decoded += 1;
                    self.all_decode.push(dus);
                    self.handle.report_decoded(dus, v.capture_us, done);
                    // Send to render thread; drop frame if the channel is full (render can't keep up).
                    let _ = self.frame_tx.try_send(pic.into());
                }
            }
            Err(e) => {
                tracing::warn!("decode failed for frame {}: {e}", v.frame_id);
                self.handle.report_dropped(1);
                self.handle.request_keyframe();
            }
        }
        Ok(Flow::Continue)
    }

    fn on_cursor_shape(&mut self, _shape: &CursorShape) {}
    fn on_cursor_state(&mut self, _state: &CursorState) {}
}

/// Query SDL2 for the display resolution, falling back to 1920x1080.
fn detect_display_size() -> (u32, u32) {
    let sdl = match sdl2::init() {
        Ok(s) => s,
        Err(_) => return (1920, 1080),
    };
    let video = match sdl.video() {
        Ok(v) => v,
        Err(_) => return (1920, 1080),
    };
    match video.current_display_mode(0) {
        Ok(mode) => (mode.w as u32, mode.h as u32),
        Err(_) => (1920, 1080),
    }
}

/// Run the SDL2 event loop and renderer on the main thread.
/// Returns when the frame channel is closed (session ended) or the user closes the window.
fn run_sdl(
    frame_rx: mpsc::Receiver<RenderFrame>,
    handle: ClientHandle,
    fullscreen: bool,
    width: u32,
    height: u32,
) -> Result<()> {
    let sdl = sdl2::init().map_err(|e| anyhow::anyhow!(e))?;
    let video = sdl.video().map_err(|e| anyhow::anyhow!(e))?;

    let mut window_builder = video.window("ezdisplay", width, height);
    if fullscreen {
        window_builder.fullscreen_desktop();
    } else {
        window_builder.resizable();
    }
    let window = window_builder
        .build()
        .context("failed to create SDL2 window")?;

    let mut canvas = window
        .into_canvas()
        .accelerated()
        .present_vsync()
        .build()
        .context("failed to create SDL2 canvas")?;

    let texture_creator = canvas.texture_creator();

    // We'll create the YUV texture lazily once we know the stream dimensions.
    let mut texture: Option<sdl2::render::Texture> = None;
    let mut tex_width = 0u32;
    let mut tex_height = 0u32;

    let mut event_pump = sdl.event_pump().map_err(|e| anyhow::anyhow!(e))?;

    // Track active finger contacts for touch input.
    let (win_w, win_h) = canvas.output_size().unwrap_or((width, height));
    let mut win_width = win_w as f64;
    let mut win_height = win_h as f64;

    'main: loop {
        // Process SDL events.
        for event in event_pump.poll_iter() {
            use sdl2::event::Event;
            match event {
                Event::Quit { .. } => break 'main,
                Event::Window {
                    win_event: sdl2::event::WindowEvent::Resized(w, h),
                    ..
                } => {
                    win_width = w as f64;
                    win_height = h as f64;
                }
                Event::FingerDown {
                    finger_id, x, y, ..
                }
                | Event::FingerMotion {
                    finger_id, x, y, ..
                } => {
                    let phase = match event {
                        Event::FingerDown { .. } => TouchContact::DOWN,
                        _ => TouchContact::MOVE,
                    };
                    handle.send_input(&Message::Touch(TouchFrame {
                        t_us: now_us(),
                        contacts: vec![TouchContact {
                            id: (finger_id % 256) as u8,
                            x: normalize(x as f64 * win_width, win_width),
                            y: normalize(y as f64 * win_height, win_height),
                            phase,
                        }],
                    }));
                }
                Event::FingerUp {
                    finger_id, x, y, ..
                } => {
                    handle.send_input(&Message::Touch(TouchFrame {
                        t_us: now_us(),
                        contacts: vec![TouchContact {
                            id: (finger_id % 256) as u8,
                            x: normalize(x as f64 * win_width, win_width),
                            y: normalize(y as f64 * win_height, win_height),
                            phase: TouchContact::UP,
                        }],
                    }));
                }
                _ => {}
            }
        }

        // Drain all pending frames, keeping only the latest.
        let mut latest = None;
        while let Ok(frame) = frame_rx.try_recv() {
            latest = Some(frame);
        }

        if let Some(frame) = latest {
            // (Re)create texture if resolution changed.
            if texture.is_none() || tex_width != frame.width || tex_height != frame.height {
                tex_width = frame.width;
                tex_height = frame.height;
                texture = Some(
                    texture_creator
                        .create_texture_streaming(
                            sdl2::pixels::PixelFormatEnum::IYUV,
                            tex_width,
                            tex_height,
                        )
                        .context("failed to create YUV texture")?,
                );
            }

            if let Some(ref mut tex) = texture {
                let y_pitch = frame.width as usize;
                let uv_pitch = (frame.width / 2) as usize;
                tex.update_yuv(None, &frame.y, y_pitch, &frame.u, uv_pitch, &frame.v, uv_pitch)
                    .map_err(|e| anyhow::anyhow!(e))?;
            }
        } else {
            // No frames available right now. Check if the channel is closed.
            match frame_rx.try_recv() {
                Err(mpsc::TryRecvError::Disconnected) => break 'main,
                Ok(_frame) => {} // got one after all, will render next loop
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        canvas.clear();
        if let Some(ref tex) = texture {
            canvas
                .copy(tex, None, None)
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        canvas.present();

        // Yield briefly so we don't spin at 100% CPU when no frames arrive.
        // vsync already rate-limits when frames are flowing.
        std::thread::sleep(Duration::from_millis(1));
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();

    // Detect or use provided display size.
    let (det_w, det_h) = detect_display_size();
    let width = args.width.unwrap_or(det_w);
    let height = args.height.unwrap_or(det_h);
    tracing::info!(width, height, "display size");

    let caps = ClientCaps {
        display: DisplayInfo {
            width_px: width,
            height_px: height,
            density_dpi: 160,
            refresh_rates_mhz: vec![60_000],
            current_refresh_mhz: 60_000,
        },
        decoders: vec![DecoderCaps {
            codec: Codec::H264,
            name: "ffmpeg".into(),
            hardware: false,
            low_latency: true,
            max_width: 0,
            max_height: 0,
            max_fps: 0,
        }],
        stylus: false,
        max_touch_points: 10,
    };

    // Connect to host.
    tracing::info!(host = %args.connect, "connecting");
    let start = std::time::Instant::now();
    let link = loop {
        match Link::connect_tcp(&args.connect).await {
            Ok(l) => break l,
            Err(e) if start.elapsed() < Duration::from_secs(args.connect_timeout) => {
                tracing::debug!("connect failed ({e}), retrying");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => {
                return Err(e).context(format!("failed to connect to {}", args.connect));
            }
        }
    };
    tracing::info!("connected");

    let mut core_cfg = ClientConfig::new("ezd-linux-client", caps);
    core_cfg.app_version = env!("CARGO_PKG_VERSION").into();

    // Channel for decoded frames → render thread. Buffer 2 frames to absorb jitter.
    let (frame_tx, frame_rx) = mpsc::sync_channel::<RenderFrame>(2);

    let handle = ClientHandle::new();
    let handler = Handler {
        handle: handle.clone(),
        decoder: None,
        frame_tx,
        frames_decoded: 0,
        all_decode: Vec::new(),
    };

    let render_handle = handle.clone();
    let fullscreen = !args.windowed;

    // Run the protocol client on a background task.
    let client_task = tokio::spawn(async move {
        let mut h = handler;
        let result = run_client(link, core_cfg, &handle, &mut h).await;
        match &result {
            Ok(outcome) => {
                let end = match &outcome.end {
                    ClientEnd::Stopped => "stopped",
                    ClientEnd::HostBye(r) => {
                        tracing::info!(reason = %r, "host said bye");
                        "host bye"
                    }
                    ClientEnd::HostEof => "host disconnected",
                    ClientEnd::TimedOut => "timed out",
                    ClientEnd::HostSilent => "host went silent",
                };
                tracing::info!(
                    frames = h.frames_decoded,
                    end,
                    "session ended"
                );
            }
            Err(e) => tracing::error!("client error: {e}"),
        }
        result
    });

    // Run SDL2 on the main thread (required by most platforms).
    run_sdl(frame_rx, render_handle, fullscreen, width, height)?;

    // If SDL exited (user closed window), abort the client task.
    client_task.abort();

    Ok(())
}
