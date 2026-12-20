//! Which of the desktop's monitors is the one being shared, so the pointer
//! lands on it whatever the layout.

/// One of the desktop's monitors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// The connector, e.g. `HDMI-A-1`.
    pub name: String,
    /// Its place in the layout, in the desktop's (scaled) coordinates.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Its mode, in pixels.
    pub mode: (u32, u32),
}

impl Output {
    /// Is `size` this monitor's, in the desktop's coordinates or in pixels
    /// (turned on its side too)? Portals differ in which one they report.
    fn measures(&self, size: (u32, u32)) -> bool {
        let (w, h) = self.mode;
        [(self.width, self.height), (w, h), (h, w)].contains(&size)
    }
}

/// What the portal says about the monitor it shares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shared {
    /// A whole monitor, not a window or a part of the screen.
    pub whole: bool,
    /// The connector: newer portals tell it.
    pub name: Option<String>,
    /// Where it is in the layout, if the portal knows.
    pub position: Option<(i32, i32)>,
    pub size: Option<(u32, u32)>,
}

/// The output `shared` is, or `None` when that can't be told for sure: a
/// click on the wrong monitor is worse than no click.
pub fn find(outputs: &[Output], shared: &Shared) -> Option<usize> {
    if !shared.whole {
        return None;
    }
    if let Some(name) = &shared.name
        && let Some(named) = outputs.iter().position(|o| o.name == *name) {
            return Some(named);
        }
    let mut fits: Vec<usize> = (0..outputs.len()).collect();
    if let Some(size) = shared.size {
        let sized: Vec<usize> = fits.iter().copied().filter(|&i| outputs[i].measures(size)).collect();
        // A size nobody has (it may have changed since) rules nothing out.
        if !sized.is_empty() {
            fits = sized;
        }
    }
    if let (Some(at), true) = (shared.position, fits.len() > 1) {
        fits.retain(|&i| (outputs[i].x, outputs[i].y) == at);
    }
    match fits[..] {
        [only] => Some(only),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: i32, (width, height): (u32, u32), mode: (u32, u32)) -> Output {
        Output { name: name.into(), x, y: 0, width, height, mode }
    }

    fn monitor(width: u32, height: u32) -> Shared {
        Shared { whole: true, size: Some((width, height)), ..Default::default() }
    }

    /// A laptop scaled to 150 %, with two equal monitors beside it.
    fn desk() -> Vec<Output> {
        vec![
            output("eDP-1", 0, (1280, 800), (1920, 1200)),
            output("DP-1", 1280, (1920, 1080), (1920, 1080)),
            output("DP-2", 3200, (1920, 1080), (1920, 1080)),
        ]
    }

    #[test]
    fn the_connectors_name_decides() {
        // Hyprland's portal says "0, 0" for every monitor: the name wins.
        let shared = Shared { name: Some("DP-2".into()), position: Some((0, 0)), ..monitor(1920, 1080) };
        assert_eq!(find(&desk(), &shared), Some(2));
    }

    #[test]
    fn without_a_name_position_and_size_do() {
        let at = |position, size| Shared { whole: true, name: None, position, size };
        assert_eq!(find(&desk(), &at(Some((3200, 0)), Some((1920, 1080)))), Some(2));
        assert_eq!(find(&desk(), &at(Some((1280, 0)), None)), Some(1));
        // The size alone, in the desktop's coordinates or in pixels.
        assert_eq!(find(&desk(), &at(None, Some((1280, 800)))), Some(0));
        assert_eq!(find(&desk(), &at(None, Some((1920, 1200)))), Some(0));
        // Turned on its side.
        assert_eq!(find(&desk(), &at(None, Some((1200, 1920)))), Some(0));
        // An unknown name is no name.
        let renamed = Shared { name: Some("HDMI-A-1".into()), ..monitor(1280, 800) };
        assert_eq!(find(&desk(), &renamed), Some(0));
    }

    #[test]
    fn one_monitor_needs_no_telling_and_a_tie_is_no_answer() {
        let any = Shared { whole: true, ..Default::default() };
        assert_eq!(find(&desk()[..1], &any), Some(0));
        assert_eq!(find(&desk()[..1], &monitor(800, 600)), Some(0));
        assert_eq!(find(&desk(), &monitor(1920, 1080)), None);
        assert_eq!(find(&desk(), &any), None);
        assert_eq!(find(&[], &any), None);
    }

    #[test]
    fn a_window_or_a_region_is_no_monitor() {
        assert_eq!(find(&desk()[..1], &Shared { whole: false, ..monitor(1280, 800) }), None);
    }
}
