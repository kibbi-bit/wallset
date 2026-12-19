use std::path::PathBuf;

use crate::config::{SlideshowOrder, SlideshowTransition, WallpaperMode};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntervalUnit {
    Minutes,
    Hours,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WallpaperDraft {
    Current {
        path: Option<PathBuf>,
    },
    Picture {
        path: PathBuf,
    },
    Color {
        value: String,
    },
    Slideshow {
        folder: PathBuf,
        interval_value: String,
        interval_unit: IntervalUnit,
        order: SlideshowOrder,
        crossfade: bool,
        crossfade_seconds: String,
    },
}

impl WallpaperDraft {
    pub fn is_applyable_against(&self, saved: Option<&WallpaperMode>) -> bool {
        self.apply_intent().is_ok_and(|mode| saved != Some(&mode))
    }

    pub fn from_mode(mode: &WallpaperMode) -> Self {
        match mode {
            WallpaperMode::Picture { path } => Self::Picture { path: path.clone() },
            WallpaperMode::Color { rgb } => Self::Color {
                value: format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
            },
            WallpaperMode::Slideshow {
                folder,
                interval_seconds,
                order,
                transition,
            } => {
                let (interval_value, interval_unit) = if interval_seconds % 3600 == 0 {
                    ((interval_seconds / 3600).to_string(), IntervalUnit::Hours)
                } else {
                    ((interval_seconds / 60).to_string(), IntervalUnit::Minutes)
                };
                let (crossfade, crossfade_seconds) = match transition {
                    SlideshowTransition::Disabled => (false, "1.0".into()),
                    SlideshowTransition::Crossfade { duration_ms } => {
                        let mut seconds = (*duration_ms as f64 / 1000.0).to_string();
                        if !seconds.contains('.') {
                            seconds.push_str(".0");
                        }
                        (true, seconds)
                    }
                };
                Self::Slideshow {
                    folder: folder.clone(),
                    interval_value,
                    interval_unit,
                    order: *order,
                    crossfade,
                    crossfade_seconds,
                }
            }
        }
    }

    pub fn apply_intent(&self) -> Result<WallpaperMode, String> {
        match self {
            Self::Current { .. } => Err("Choose Picture, Color, or Slideshow".into()),
            Self::Picture { path } => Ok(WallpaperMode::Picture { path: path.clone() }),
            Self::Color { value } => parse_color(value)
                .map(|rgb| WallpaperMode::Color { rgb })
                .ok_or_else(|| "Enter a color as #RRGGBB".into()),
            Self::Slideshow {
                folder,
                interval_value,
                interval_unit,
                order,
                crossfade,
                crossfade_seconds,
            } => {
                let value: u64 = interval_value
                    .trim()
                    .parse()
                    .map_err(|_| "Enter a whole-number interval".to_string())?;
                let multiplier = match interval_unit {
                    IntervalUnit::Minutes => 60,
                    IntervalUnit::Hours => 3600,
                };
                let interval_seconds = value
                    .checked_mul(multiplier)
                    .ok_or_else(|| "The interval is too large".to_string())?;
                if interval_seconds < 60 {
                    return Err("The minimum interval is one minute".into());
                }
                let transition = if *crossfade {
                    let seconds = crossfade_seconds.trim();
                    let duration = seconds
                        .parse::<f64>()
                        .ok()
                        .filter(|value| (0.2..=5.0).contains(value))
                        .filter(|_| {
                            seconds
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || byte == b'.')
                        })
                        .ok_or("Enter a crossfade duration from 0.2 to 5.0 seconds")?;
                    SlideshowTransition::Crossfade {
                        duration_ms: (duration * 1000.0).round() as u64,
                    }
                } else {
                    SlideshowTransition::Disabled
                };
                Ok(WallpaperMode::Slideshow {
                    folder: folder.clone(),
                    interval_seconds,
                    order: *order,
                    transition,
                })
            }
        }
    }

    pub fn color_rgb(&self) -> Option<[u8; 3]> {
        if let Self::Color { value } = self {
            parse_color(value)
        } else {
            None
        }
    }
}

fn parse_color(value: &str) -> Option<[u8; 3]> {
    let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    Some([
        u8::from_str_radix(&hex[0..2], 16).ok()?,
        u8::from_str_radix(&hex[2..4], 16).ok()?,
        u8::from_str_radix(&hex[4..6], 16).ok()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_wallpaper_mode_round_trips_through_a_draft() {
        let modes = [
            WallpaperMode::Picture {
                path: "a.jpg".into(),
            },
            WallpaperMode::Color {
                rgb: [0x12, 0xab, 0xef],
            },
            WallpaperMode::Slideshow {
                folder: "images".into(),
                interval_seconds: 3600,
                order: SlideshowOrder::Random,
                transition: SlideshowTransition::Disabled,
            },
            WallpaperMode::Slideshow {
                folder: "images".into(),
                interval_seconds: 900,
                order: SlideshowOrder::DateAdded,
                transition: SlideshowTransition::Disabled,
            },
        ];
        for mode in modes {
            assert_eq!(
                WallpaperDraft::from_mode(&mode).apply_intent().unwrap(),
                mode
            );
        }
    }

    #[test]
    fn interval_normalizes_to_hours_only_when_exact() {
        let exact = WallpaperDraft::from_mode(&WallpaperMode::Slideshow {
            folder: "images".into(),
            interval_seconds: 7200,
            order: SlideshowOrder::Random,
            transition: SlideshowTransition::Disabled,
        });
        let partial = WallpaperDraft::from_mode(&WallpaperMode::Slideshow {
            folder: "images".into(),
            interval_seconds: 5400,
            order: SlideshowOrder::Random,
            transition: SlideshowTransition::Disabled,
        });
        assert!(matches!(
            exact,
            WallpaperDraft::Slideshow {
                interval_unit: IntervalUnit::Hours,
                ..
            }
        ));
        assert!(matches!(
            partial,
            WallpaperDraft::Slideshow {
                interval_unit: IntervalUnit::Minutes,
                ..
            }
        ));
    }

    #[test]
    fn crossfade_accepts_decimal_seconds_with_inclusive_limits() {
        for (seconds, expected) in [
            ("0.2", Some(200)),
            ("1.375", Some(1375)),
            ("5.0", Some(5000)),
            ("0.199", None),
            ("5.001", None),
            ("NaN", None),
            ("1e0", None),
            ("", None),
        ] {
            let draft = WallpaperDraft::Slideshow {
                folder: "images".into(),
                interval_value: "1".into(),
                interval_unit: IntervalUnit::Minutes,
                order: SlideshowOrder::DateAdded,
                crossfade: true,
                crossfade_seconds: seconds.into(),
            };
            assert_eq!(
                draft.apply_intent().ok().map(|mode| {
                    let WallpaperMode::Slideshow {
                        transition: SlideshowTransition::Crossfade { duration_ms },
                        ..
                    } = mode
                    else {
                        panic!("expected crossfade");
                    };
                    duration_ms
                }),
                expected,
                "{seconds}"
            );
        }
    }

    #[test]
    fn invalid_values_do_not_create_an_apply_intent() {
        assert!(
            WallpaperDraft::Color {
                value: "bad".into()
            }
            .apply_intent()
            .is_err()
        );
        assert!(
            WallpaperDraft::Slideshow {
                folder: "images".into(),
                interval_value: "0".into(),
                interval_unit: IntervalUnit::Minutes,
                order: SlideshowOrder::DateAdded,
                crossfade: false,
                crossfade_seconds: "1.0".into(),
            }
            .apply_intent()
            .is_err()
        );
    }

    #[test]
    fn only_a_valid_semantic_change_is_applyable() {
        let saved = WallpaperMode::Slideshow {
            folder: "images".into(),
            interval_seconds: 3600,
            order: SlideshowOrder::Random,
            transition: SlideshowTransition::Disabled,
        };
        let unchanged = WallpaperDraft::Slideshow {
            folder: "images".into(),
            interval_value: "60".into(),
            interval_unit: IntervalUnit::Minutes,
            order: SlideshowOrder::Random,
            crossfade: false,
            crossfade_seconds: "1.0".into(),
        };
        let changed = WallpaperDraft::Slideshow {
            folder: "images".into(),
            interval_value: "60".into(),
            interval_unit: IntervalUnit::Minutes,
            order: SlideshowOrder::DateAdded,
            crossfade: false,
            crossfade_seconds: "1.0".into(),
        };

        assert!(!unchanged.is_applyable_against(Some(&saved)));
        assert!(changed.is_applyable_against(Some(&saved)));
        assert!(
            WallpaperDraft::Picture {
                path: "new.jpg".into()
            }
            .is_applyable_against(None)
        );
        assert!(
            !WallpaperDraft::Color {
                value: "invalid".into()
            }
            .is_applyable_against(None)
        );
    }
}
