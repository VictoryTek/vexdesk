//! The finger that is the pointer: on a touch screen the first one down is
//! the left button, as in the Linux Viewer, and the others do nothing.
//! winit reports a pen the same way, so its tip clicks too; a hovering pen
//! does nothing.

use winit::event::TouchPhase;

/// What the pointer finger does, always where the finger is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    Press,
    Move,
    Release,
}

/// The id of the finger that is the pointer, while one is down.
#[derive(Default)]
pub struct Finger(Option<u64>);

impl Finger {
    /// What `phase` of finger `id` does, or `None` for nothing.
    pub fn on(&mut self, id: u64, phase: TouchPhase) -> Option<Act> {
        if phase == TouchPhase::Started {
            if self.0.is_some() {
                return None;
            }
            self.0 = Some(id);
            return Some(Act::Press);
        }
        if self.0 != Some(id) {
            return None;
        }
        if phase == TouchPhase::Moved {
            return Some(Act::Move);
        }
        self.0 = None;
        Some(Act::Release)
    }

    /// Forget the finger, whose lift may never come: a system gesture can
    /// take it. True when there was one, so the button has to be released.
    pub fn drop_finger(&mut self) -> bool {
        self.0.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TouchPhase::{Cancelled, Ended, Moved, Started};

    #[test]
    fn a_finger_presses_drags_and_releases() {
        let mut f = Finger::default();
        assert_eq!(f.on(7, Started), Some(Act::Press));
        assert_eq!(f.on(7, Moved), Some(Act::Move));
        assert_eq!(f.on(7, Ended), Some(Act::Release));
        assert_eq!(f.on(8, Started), Some(Act::Press));
    }

    #[test]
    fn other_fingers_are_ignored() {
        let mut f = Finger::default();
        f.on(7, Started);
        assert_eq!(f.on(8, Started), None);
        assert_eq!(f.on(8, Moved), None);
        assert_eq!(f.on(8, Ended), None);
        assert_eq!(f.on(7, Moved), Some(Act::Move));
    }

    #[test]
    fn a_finger_left_down_does_not_take_over() {
        let mut f = Finger::default();
        f.on(7, Started);
        f.on(8, Started);
        f.on(7, Ended);
        assert_eq!(f.on(8, Moved), None);
        assert_eq!(f.on(8, Ended), None);
        // The next finger down is the pointer again.
        assert_eq!(f.on(9, Started), Some(Act::Press));
    }

    #[test]
    fn a_cancelled_finger_releases_the_button() {
        let mut f = Finger::default();
        f.on(7, Started);
        assert_eq!(f.on(7, Cancelled), Some(Act::Release));
    }

    #[test]
    fn a_finger_dropped_with_the_window_releases_once() {
        let mut f = Finger::default();
        assert!(!f.drop_finger());
        f.on(7, Started);
        assert!(f.drop_finger());
        // Its lift, if it still comes, is nothing.
        assert_eq!(f.on(7, Ended), None);
        assert_eq!(f.on(8, Started), Some(Act::Press));
    }

    #[test]
    fn a_finger_never_seen_going_down_is_ignored() {
        // A pen hovering sends moves with no start.
        let mut f = Finger::default();
        assert_eq!(f.on(7, Moved), None);
        assert_eq!(f.on(7, Ended), None);
    }
}
