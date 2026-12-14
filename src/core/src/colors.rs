//! Colors for projects (`+project`).
//!
//! Every project gets a stable color from a small palette, derived from its
//! name, so the same project has the same color on every device without any
//! setup. A user can pin a different palette color per project in the
//! preferences (`project_colors`).

use std::collections::HashMap;

/// One palette entry: a stable key (stored in preferences), an English name
/// (translated via `t()` in the UIs) and a hex color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectColor {
    pub key: &'static str,
    pub name: &'static str,
    pub hex: &'static str,
}

/// GNOME HIG palette, mid tones that read well in light and dark mode.
pub const PALETTE: &[ProjectColor] = &[
    ProjectColor { key: "blue", name: "Blue", hex: "#3584e4" },
    ProjectColor { key: "green", name: "Green", hex: "#2ec27e" },
    ProjectColor { key: "yellow", name: "Yellow", hex: "#e5a50a" },
    ProjectColor { key: "orange", name: "Orange", hex: "#ff7800" },
    ProjectColor { key: "red", name: "Red", hex: "#e01b24" },
    ProjectColor { key: "purple", name: "Purple", hex: "#9141ac" },
    ProjectColor { key: "pink", name: "Pink", hex: "#d6569f" },
    ProjectColor { key: "teal", name: "Teal", hex: "#2190a4" },
    ProjectColor { key: "brown", name: "Brown", hex: "#986a44" },
    ProjectColor { key: "slate", name: "Slate", hex: "#6f8396" },
];

/// Normalized lookup key for a project name: case-insensitive, without a
/// leading `+` and surrounding whitespace or quotes.
pub fn project_key(project: &str) -> String {
    project
        .trim()
        .trim_start_matches('+')
        .trim_matches('"')
        .trim()
        .to_lowercase()
}

/// Index into [`PALETTE`] derived only from the project name (FNV-1a), so it
/// is identical across runs, devices and platforms.
pub fn default_color_index(project: &str) -> usize {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in project_key(project).bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    (hash % PALETTE.len() as u32) as usize
}

/// Palette index for a palette key (`"blue"`, …).
pub fn index_for_key(key: &str) -> Option<usize> {
    PALETTE.iter().position(|c| c.key == key)
}

/// The color for `project`, honoring a user override from `overrides`
/// (project key → palette key). Unknown override keys fall back to the
/// default color.
pub fn project_color_index(project: &str, overrides: &HashMap<String, String>) -> usize {
    overrides
        .get(&project_key(project))
        .and_then(|key| index_for_key(key))
        .unwrap_or_else(|| default_color_index(project))
}

pub fn project_color(project: &str, overrides: &HashMap<String, String>) -> &'static ProjectColor {
    &PALETTE[project_color_index(project, overrides)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_color_is_stable_and_case_insensitive() {
        let a = default_color_index("Work");
        assert_eq!(a, default_color_index("work"));
        assert_eq!(a, default_color_index("+Work"));
        assert_eq!(a, default_color_index("  work "));
        assert!(a < PALETTE.len());
    }

    #[test]
    fn known_values_do_not_change_between_releases() {
        // Pinned so a refactor can't silently recolor everyone's projects.
        assert_eq!(default_color_index("work"), default_color_index("Work"));
        let pinned: Vec<usize> = ["work", "home", "health", "shopping"]
            .iter()
            .map(|p| default_color_index(p))
            .collect();
        assert_eq!(pinned, PINNED);
    }

    const PINNED: [usize; 4] = [4, 6, 9, 7];

    #[test]
    fn override_wins_and_bad_override_falls_back() {
        let mut overrides = HashMap::new();
        overrides.insert("work".to_string(), "purple".to_string());
        assert_eq!(project_color("Work", &overrides).key, "purple");
        overrides.insert("work".to_string(), "no-such-color".to_string());
        assert_eq!(project_color_index("Work", &overrides), default_color_index("Work"));
    }

    #[test]
    fn palette_keys_are_unique() {
        let mut keys: Vec<_> = PALETTE.iter().map(|c| c.key).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), PALETTE.len());
    }
}
