//! Screen orientation for the Turing 3.5" display push.

use serde::{Deserialize, Serialize};

/// Which way the small screen is mounted. The physical panel is 320×480, so
/// landscape is the rotated/transposed view of the same picture; the key is
/// passed straight through as the Python pusher's `--orient` argument
/// (`screen_loop.py` argparse `choices=["portrait", "landscape"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ScreenOrientation {
    /// 480×320, the default and the layout the screen was first tuned for.
    #[default]
    Landscape,
    /// 320×480, cards stacked vertically.
    Portrait,
}

impl ScreenOrientation {
    pub const ALL: [ScreenOrientation; 2] = [Self::Landscape, Self::Portrait];

    pub fn label(self) -> &'static str {
        match self {
            Self::Landscape => "横屏",
            Self::Portrait => "竖屏",
        }
    }

    /// Persisted key — also the exact `--orient` value the pusher expects.
    pub fn key(self) -> &'static str {
        match self {
            Self::Landscape => "landscape",
            Self::Portrait => "portrait",
        }
    }

    /// Map a persisted key back to an orientation; unknown values fall back to
    /// the default (landscape), matching the pusher's own default.
    pub fn from_key(key: &str) -> Self {
        Self::ALL
            .iter()
            .copied()
            .find(|o| o.key() == key)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_key_round_trips_and_falls_back_to_landscape() {
        for orientation in ScreenOrientation::ALL {
            assert_eq!(ScreenOrientation::from_key(orientation.key()), orientation);
        }
        assert_eq!(
            ScreenOrientation::from_key("unknown"),
            ScreenOrientation::Landscape
        );
        assert_eq!(
            ScreenOrientation::from_key(""),
            ScreenOrientation::Landscape
        );
    }

    /// The persisted keys are the Python pusher's `--orient` choices; a rename
    /// here would silently make the resident process fail to start.
    #[test]
    fn keys_match_the_pusher_orient_choices() {
        let keys: Vec<&str> = ScreenOrientation::ALL.iter().map(|o| o.key()).collect();
        assert_eq!(keys, vec!["landscape", "portrait"]);
    }
}
