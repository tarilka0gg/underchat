//! Sound devices for calls: microphones and outputs as PulseAudio (or
//! PipeWire's pulse server) knows them, from `pactl list` (plain text with
//! LC_ALL=C: its JSON output is broken for sources on some versions).

use std::process::Command;

/// A device: its PulseAudio name (what the engines open) and the words a
/// person reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub name: String,
    pub description: String,
}

/// Microphones (`input`) or outputs, monitors left out; empty when pactl
/// isn't there.
pub fn list(input: bool) -> Vec<Device> {
    let out = Command::new("pactl").env("LC_ALL", "C").args(["list", if input { "sources" } else { "sinks" }]).output();
    match out {
        Ok(o) if o.status.success() => parse(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    }
}

/// The default device's name.
pub fn default(input: bool) -> Option<String> {
    let o = Command::new("pactl").env("LC_ALL", "C").arg(if input { "get-default-source" } else { "get-default-sink" }).output().ok()?;
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (o.status.success() && !s.is_empty()).then_some(s)
}

fn parse(text: &str) -> Vec<Device> {
    let mut out = Vec::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(n) = t.strip_prefix("Name: ") {
            name = Some(n.to_string());
        } else if let Some(d) = t.strip_prefix("Description: ")
            && let Some(n) = name.take()
            // what an output plays, offered as a microphone: not one
            && !n.ends_with(".monitor")
        {
            out.push(Device { name: n, description: d.to_string() });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pactl_and_leaves_monitors_out() {
        let text = "Source #43\n\tState: SUSPENDED\n\tName: noise_cancel_mic\n\tDescription: Noise Canceling Source\n\tDriver: PipeWire\n\nSource #62\n\tName: alsa_output.usb.monitor\n\tDescription: Monitor of USB\n\nSource #63\n\tName: alsa_input.usb\n\tDescription: DGM20 USB Microphone Analog Stereo\n";
        let d = parse(text);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].name, "noise_cancel_mic");
        assert_eq!(d[1].description, "DGM20 USB Microphone Analog Stereo");
    }
}
