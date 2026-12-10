//! Picks the backend for the running desktop.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use gliff_backend::{Backend, OutputInfo};
use gliff_proto::OutputInfo as ProtoOutput;
use gnome_backend::GnomeBackend;
use hypr_wl::Target;

use crate::hypr_backend::HyprBackend;

/// Hyprland when an instance is running, else GNOME.
pub fn discover(target: &Target) -> Result<Arc<dyn Backend>> {
    let hypr = match HyprBackend::discover(target) {
        Ok(backend) => return Ok(Arc::new(backend)),
        Err(e) => e,
    };
    match GnomeBackend::discover() {
        Ok(backend) => Ok(Arc::new(backend)),
        Err(gnome) => Err(anyhow!(
            "no supported desktop found. Hyprland: {hypr:#}. GNOME: {gnome:#}"
        )),
    }
}

/// `HelloAck.outputs`: every screen on the host, so a viewer can offer them.
/// A host that cannot list its screens still names the one it serves.
pub fn hello_outputs(listed: Result<Vec<OutputInfo>>, served: ProtoOutput) -> Vec<ProtoOutput> {
    let Ok(listed) = listed else {
        return vec![served];
    };
    listed
        .into_iter()
        .filter(|m| !m.disabled)
        .map(|m| {
            let turned = m.transform & 1 != 0;
            ProtoOutput {
                name: m.name,
                width: if turned { m.height } else { m.width },
                height: if turned { m.width } else { m.height },
                scale_milli: (m.scale * 1000.0).round() as u32,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, width: u32, height: u32, scale: f32, transform: i32) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            width,
            height,
            scale,
            transform,
            x: 0,
            y: 0,
            focused: false,
            disabled: false,
        }
    }

    fn proto(name: &str, width: u32, height: u32, scale_milli: u32) -> ProtoOutput {
        ProtoOutput {
            name: name.into(),
            width,
            height,
            scale_milli,
        }
    }

    #[test]
    fn every_screen_is_listed_as_it_is_seen() {
        let listed = Ok(vec![
            monitor("DP-1", 2560, 1440, 1.25, 0),
            // Turned a quarter: taller than wide.
            monitor("HDMI-A-1", 1920, 1080, 1.0, 1),
            OutputInfo {
                disabled: true,
                ..monitor("DP-2", 1920, 1080, 1.0, 0)
            },
        ]);
        assert_eq!(
            hello_outputs(listed, proto("DP-1", 2560, 1440, 1250)),
            vec![
                proto("DP-1", 2560, 1440, 1250),
                proto("HDMI-A-1", 1080, 1920, 1000),
            ]
        );
    }

    #[test]
    fn a_host_that_cannot_list_names_the_screen_it_serves() {
        let served = proto("DP-1", 1920, 1080, 1000);
        assert_eq!(
            hello_outputs(Err(anyhow!("no list")), served.clone()),
            vec![served]
        );
    }
}
