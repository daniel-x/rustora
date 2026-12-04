// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! Port of `PlayerProfile` and `PlayerBadge`: the forum profile of a registered player, as the player database
//! answers the request for a key fingerprint.

use rustora_core::miniyaml::{MiniYaml, MiniYamlNode};

/// `PlayerBadge`.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerBadge {
    pub label: String,
    pub icon: Option<String>,
    pub icon2x: Option<String>,
    pub icon3x: Option<String>,
}

/// `PlayerProfile`, the fields that the client uses.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerProfile {
    pub profile_name: String,
    pub profile_rank: String,
    pub key_revoked: bool,
    pub badges: Vec<PlayerBadge>,
}

fn value(yaml: &MiniYaml, key: &str) -> Option<String> {
    yaml.nodes.iter().find(|n| n.key == key).and_then(|n| n.value.value.clone())
}

/// `PlayerDatabase.LoadBadge`: a badge needs a label.
fn load_badge(yaml: &MiniYaml) -> Option<PlayerBadge> {
    Some(PlayerBadge {
        label: value(yaml, "Label")?,
        icon: value(yaml, "Icon24"),
        icon2x: value(yaml, "Icon48"),
        icon3x: value(yaml, "Icon72"),
    })
}

/// The profile of the `Player` node of a database answer.
pub fn load_profile(player: &MiniYaml) -> PlayerProfile {
    let badges = player
        .nodes
        .iter()
        .find(|n| n.key == "Badges")
        .map(|b| b.value.nodes.iter().filter_map(|n| load_badge(&n.value)).collect())
        .unwrap_or_default();
    PlayerProfile {
        profile_name: value(player, "ProfileName").unwrap_or_default(),
        profile_rank: value(player, "ProfileRank").unwrap_or_else(|| "Registered Player".to_string()),
        key_revoked: value(player, "KeyRevoked").is_some_and(|v| v.eq_ignore_ascii_case("true")),
        badges,
    }
}

/// Parses the response of the profile request: a `Player` node.
pub fn parse_profile(text: &str) -> Option<PlayerProfile> {
    let nodes: Vec<MiniYamlNode> = MiniYaml::from_str(text, "profile", true).ok()?;
    let player = nodes.into_iter().next().filter(|n| n.key == "Player")?;
    Some(load_profile(&player.value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_profile_with_badges() {
        let text = "Player:\n\tFingerprint: abc\n\tProfileID: 7\n\tProfileName: someone\n\tProfileRank: Moderator\n\tBadges:\n\t\tBadge@0:\n\t\t\tLabel: Supporter\n\t\t\tIcon24: https://x/24.png\n\t\t\tIcon48: https://x/48.png\n\t\tBadge@1:\n\t\t\tIcon24: https://x/no-label.png\n";
        let profile = parse_profile(text).expect("profile");
        assert_eq!(profile.profile_name, "someone");
        assert_eq!(profile.profile_rank, "Moderator");
        assert!(!profile.key_revoked);
        assert_eq!(profile.badges.len(), 1);
        assert_eq!(profile.badges[0].icon2x.as_deref(), Some("https://x/48.png"));
        assert_eq!(parse_profile("Error: unknown\n"), None);
    }

    #[test]
    fn reads_a_revoked_key() {
        let profile = parse_profile("Player:\n\tKeyRevoked: True\n").expect("profile");
        assert!(profile.key_revoked);
        assert_eq!(profile.profile_rank, "Registered Player");
    }
}
