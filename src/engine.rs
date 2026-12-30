//! Where the renderer's sound goes: an audio device, or a file.
use crate::control::{Control, Reply};
use crate::render::{flush_denormals, Renderer, BLOCK};
use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use rosc::{OscMessage, OscPacket, OscType};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub fn play(device: &Device, config: &StreamConfig, format: SampleFormat, renderer: Renderer, load: Arc<AtomicU32>) -> Result<Stream> {
    let stream = match format {
        SampleFormat::I16 => build::<i16>(device, config, renderer, load),
        SampleFormat::I32 => build::<i32>(device, config, renderer, load),
        SampleFormat::U16 => build::<u16>(device, config, renderer, load),
        SampleFormat::F32 => build::<f32>(device, config, renderer, load),
        SampleFormat::F64 => build::<f64>(device, config, renderer, load),
        other => bail!("unsupported sample format {other}"),
    }?;
    stream.play().context("Failed to start audio stream")?;
    Ok(stream)
}

fn build<S: SizedSample + FromSample<f32>>(device: &Device, config: &StreamConfig, mut renderer: Renderer, load: Arc<AtomicU32>) -> Result<Stream> {
    let rate = config.sample_rate.0 as f32;
    let channels = config.channels as usize;
    let (mut left, mut right) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    #[cfg(windows)]
    let mut raised = false;
    let run = move |data: &mut [S], _: &cpal::OutputCallbackInfo| {
        // The same as its helpers have; elsewhere the system's audio API sees to it.
        #[cfg(windows)]
        if !std::mem::replace(&mut raised, true) {
            crate::pool::make_realtime(std::time::Duration::from_secs_f32((data.len() / channels) as f32 / rate));
        }
        flush_denormals();
        let began = Instant::now();
        let frames = data.len() / channels;
        for data in data.chunks_mut(BLOCK * channels) {
            let n = data.len() / channels;
            renderer.render(&mut left[..n], &mut right[..n]);
            for (i, frame) in data.chunks_exact_mut(channels).enumerate() {
                let safe = |v: f32| if v.is_finite() { v } else { 0.0 };
                let (l, r) = (safe(left[i]), safe(right[i]));
                match frame {
                    [mono] => *mono = S::from_sample(0.5 * (l + r)),
                    [a, b, rest @ ..] => {
                        *a = S::from_sample(l);
                        *b = S::from_sample(r);
                        rest.fill(S::EQUILIBRIUM);
                    }
                    [] => {}
                }
            }
        }
        // In thousandths, as a whole number has an atomic maximum.
        load.fetch_max((began.elapsed().as_secs_f32() * rate / frames.max(1) as f32 * 1000.0) as u32, Ordering::Relaxed);
    };
    Ok(device.build_output_stream(config, run, |e| log::error!("Audio stream error: {e}"), None)?)
}

/// `[[seconds, "/address", args...], ...]`: whole numbers become OSC ints, others floats, objects JSON strings.
fn read_score(path: &Path) -> Result<Vec<(f64, OscPacket)>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let lines: Vec<Vec<serde_json::Value>> = serde_json::from_str(&text).context("bad score")?;
    let mut score = Vec::new();
    for line in lines {
        let (Some(time), Some(addr)) = (line.first().and_then(|t| t.as_f64()), line.get(1).and_then(|a| a.as_str())) else { bail!("bad score line {line:?}") };
        let args = line[2..]
            .iter()
            .map(|v| match v {
                serde_json::Value::Number(n) => n.as_i64().and_then(|i| i32::try_from(i).ok()).map_or_else(|| OscType::Double(n.as_f64().unwrap_or(0.0)), OscType::Int),
                serde_json::Value::String(s) => OscType::String(s.clone()),
                other => OscType::String(other.to_string()),
            })
            .collect();
        score.push((time, OscPacket::Message(OscMessage { addr: addr.into(), args })));
    }
    score.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(score)
}

pub fn render_file(path: &Path, score: Option<&Path>, seconds: f64, sample_rate: u32, control: &mut Control, mut renderer: Renderer) -> Result<Renderer> {
    flush_denormals();
    let score = score.map(read_score).transpose()?.unwrap_or_default();
    let print = |packet: &OscPacket| {
        if let OscPacket::Message(m) = packet {
            let text = |a: &OscType| match a {
                OscType::String(s) => s.clone(),
                other => format!("{other:?}"),
            };
            println!("{} {}", m.addr, m.args.iter().map(text).collect::<Vec<_>>().join(" "));
        }
    };
    let reply = Reply { client: 0, trusted: true, send: Arc::new(print) };
    let total = (seconds * sample_rate as f64) as usize;
    let mut out = Vec::with_capacity(total * 8 + 58);
    let mut next = 0;
    let mut at = 0;
    let began = std::time::Instant::now();
    while at < total {
        while next < score.len() && score[next].0 * (sample_rate as f64) < (at + 1) as f64 {
            control.router.lock().unwrap().packet(&score[next].1, &reply);
            next += 1;
            while let Ok(message) = control.inbox.try_recv() {
                control.handle(message);
            }
        }
        control.tidy();
        let n = BLOCK.min(total - at);
        let (mut left, mut right) = ([0.0; BLOCK], [0.0; BLOCK]);
        renderer.render(&mut left[..n], &mut right[..n]);
        for i in 0..n {
            out.extend_from_slice(&left[i].to_le_bytes());
            out.extend_from_slice(&right[i].to_le_bytes());
        }
        at += n;
    }
    log::info!("Rendered {seconds} s in {:.2} s", began.elapsed().as_secs_f64());

    let mut file = std::fs::File::create(path).with_context(|| format!("cannot write {}", path.display()))?;
    let data = out.len() as u32;
    let mut header = Vec::new();
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(data + 36).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    // Float samples, stereo.
    header.extend_from_slice(&3u16.to_le_bytes());
    header.extend_from_slice(&2u16.to_le_bytes());
    header.extend_from_slice(&sample_rate.to_le_bytes());
    header.extend_from_slice(&(sample_rate * 8).to_le_bytes());
    header.extend_from_slice(&8u16.to_le_bytes());
    header.extend_from_slice(&32u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data.to_le_bytes());
    file.write_all(&header)?;
    file.write_all(&out)?;
    Ok(renderer)
}
