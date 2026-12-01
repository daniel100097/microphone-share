use std::io;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// One 20 ms frame of 48 kHz mono signed 16-bit little-endian PCM.
pub const FRAME_BYTES: usize = 1_920;

const SOURCE_NAME: &str = "micshare_remote";

fn pactl(args: &[&str]) -> io::Result<String> {
    let output = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|error| io::Error::other(format!("Could not run pactl: {error}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "pactl {}: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn capture_source<'a>(sources: &'a str, default: &str) -> Option<&'a str> {
    let mut inputs = sources
        .lines()
        .filter_map(|row| row.split('\t').nth(1))
        .filter(|name| !name.ends_with(".monitor") && !name.starts_with(SOURCE_NAME));
    inputs
        .clone()
        .find(|name| *name == default)
        .or_else(|| inputs.next())
}

fn pacat(mode: &str, device: &str) -> Command {
    let mut cmd = Command::new("pacat");
    cmd.args([
        mode,
        "--raw",
        "--format=s16le",
        "--rate=48000",
        "--channels=1",
        "--channel-map=mono",
        "--latency-msec=40",
        "--process-time-msec=20",
        "--client-name=Microphone Share",
        "--stream-name=Microphone Share",
        "--device",
        device,
    ]);
    cmd
}

#[derive(Default)]
pub struct Audio {
    children: Vec<Child>,
    modules: Vec<u32>,
}

/// Keep the guard alive while using the pipes. Dropping it unblocks both workers.
pub fn open(share_microphone: bool) -> io::Result<(Audio, Option<ChildStdout>, ChildStdin)> {
    // Pin the chosen input before creating our own virtual source.
    let input = if share_microphone {
        let sources = pactl(&["list", "short", "sources"])?;
        let default = pactl(&["get-default-source"]).unwrap_or_default();
        capture_source(&sources, &default).map(str::to_owned)
    } else {
        None
    };

    let mut audio = Audio::default();
    let sink = format!("micshare_feed_{}", std::process::id());
    audio.load(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={sink}"),
        "channels=1",
        "channel_map=mono",
        "rate=48000",
        "format=s16le",
        "sink_properties=\"device.description='Microphone Share Feed' device.class=abstract priority.session=1\"",
    ])?;
    audio.load(&[
        "load-module",
        "module-remap-source",
        &format!("master={sink}.monitor"),
        &format!("source_name={SOURCE_NAME}"),
        "channels=1",
        "channel_map=mono",
        "rate=48000",
        "format=s16le",
        "source_properties=\"device.description='Shared Microphone' device.icon_name=audio-input-microphone priority.session=1\"",
    ])?;

    let mut playback = pacat("--playback", &sink)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| io::Error::other(format!("Could not start pacat: {error}")))?;
    let writer = playback.stdin.take().expect("piped playback stdin");
    audio.children.push(playback);

    let reader = if let Some(input) = input {
        let mut capture = pacat("--record", &input)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| io::Error::other(format!("Could not start pacat: {error}")))?;
        let reader = capture.stdout.take().expect("piped capture stdout");
        audio.children.push(capture);
        Some(reader)
    } else {
        None
    };
    Ok((audio, reader, writer))
}

impl Audio {
    fn load(&mut self, args: &[&str]) -> io::Result<()> {
        let id = pactl(args)?
            .parse()
            .map_err(|_| io::Error::other("Audio server returned an invalid module ID"))?;
        self.modules.push(id);
        Ok(())
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Remove the remapped source before its backing sink, also on partial startup.
        for id in self.modules.iter().rev() {
            if let Err(error) = pactl(&["unload-module", &id.to_string()]) {
                eprintln!("{error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_local_input_even_when_virtual_microphone_is_default() {
        let sources =
            "1\tmicshare_feed_42.monitor\tx\n2\tmicshare_remote\tx\n3\tusb_mic\tx\n4\twebcam\tx";
        assert_eq!(capture_source(sources, "micshare_remote"), Some("usb_mic"));
        assert_eq!(capture_source(sources, "webcam"), Some("webcam"));
        assert_eq!(
            capture_source("1\toutput.monitor\tx", "output.monitor"),
            None
        );
    }
}
