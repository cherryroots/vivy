//! The features. The whole bot is the list in [`all`].
//!
//! To add a feature: create a folder here with a struct that implements
//! [`crate::core::Feature`], then add one line to [`all`].

pub mod ai_detect;
pub mod antigravity;
pub mod cards;
pub mod chat;
pub mod control_panel;
pub mod dashboard;
pub mod drawing;
pub mod games;
pub mod help;
pub mod media_studio;
pub mod memory;
pub mod music;
pub mod physics;
pub mod reminders;
pub mod routines;
pub mod sandbox;
pub mod snails;
pub mod tinyfish;
pub mod voice;
pub mod wheel;

use std::sync::Arc;

use crate::core::Feature;

pub fn all() -> Vec<Arc<dyn Feature>> {
    vec![
        Arc::new(reminders::Reminders::default()),
        Arc::new(routines::Routines::default()),
        Arc::new(cards::Cards),
        Arc::new(wheel::Wheel),
        Arc::new(control_panel::ControlPanel),
        Arc::new(memory::Memory),
        Arc::new(snails::Snails::default()),
        Arc::new(voice::Voice::default()),
        Arc::new(drawing::Drawing::default()),
        Arc::new(music::Music::default()),
        Arc::new(physics::Physics),
        Arc::new(media_studio::MediaStudio),
        Arc::new(sandbox::Sandbox),
        Arc::new(antigravity::Antigravity),
        Arc::new(games::Games),
        Arc::new(help::Help),
        Arc::new(dashboard::Dashboard),
        Arc::new(tinyfish::TinyFish),
        Arc::new(ai_detect::AiDetect),
        Arc::new(chat::Chat::default()),
    ]
}

/// Deserializes every feature's `[features.<name>]` settings so unknown keys are recorded
/// on `config`. Used by the whole-repo config smoke test in `main.rs`.
pub fn check_all_settings(config: &crate::core::config::Config) -> anyhow::Result<()> {
    #[derive(Default, serde::Deserialize)]
    struct GateOnly {}

    let checked = [
        "ai_detect",
        "antigravity",
        "cards",
        "chat",
        "control_panel",
        "dashboard",
        "drawing",
        "games",
        "help",
        "media_studio",
        "memory",
        "music",
        "physics",
        "reminders",
        "routines",
        "sandbox",
        "snails",
        "tinyfish",
        "voice",
        "wheel",
    ];
    let mut actual: Vec<&str> = all().iter().map(|f| f.name()).collect();
    actual.sort();
    assert_eq!(
        actual, checked,
        "update features::check_all_settings when adding or removing a feature"
    );

    config.feature::<ai_detect::Settings>("ai_detect")?;
    config.feature::<antigravity::Settings>("antigravity")?;
    config.feature::<GateOnly>("cards")?;
    config.feature::<chat::chime::Settings>("chat")?;
    config.feature::<control_panel::Settings>("control_panel")?;
    config.feature::<GateOnly>("dashboard")?;
    config.feature::<drawing::Settings>("drawing")?;
    config.feature::<games::Settings>("games")?;
    config.feature::<GateOnly>("help")?;
    config.feature::<media_studio::Settings>("media_studio")?;
    memory::check_settings(config)?;
    config.feature::<music::Settings>("music")?;
    config.feature::<physics::Settings>("physics")?;
    config.feature::<GateOnly>("reminders")?;
    config.feature::<routines::Settings>("routines")?;
    config.feature::<sandbox::Settings>("sandbox")?;
    config.feature::<snails::Settings>("snails")?;
    config.feature::<tinyfish::Settings>("tinyfish")?;
    config.feature::<voice::Settings>("voice")?;
    config.feature::<GateOnly>("wheel")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Discord refuses the whole list when one command breaks its rules (a description too
    /// long, an option name with a capital), so every command is checked here.
    #[test]
    fn every_command_fits_discords_rules() {
        let mut names = std::collections::HashSet::new();
        let mut message_commands = 0usize;
        for feature in all() {
            for command in feature.commands() {
                let definition = &command.definition;
                if definition.kind == twilight_model::application::command::CommandType::Message {
                    message_commands += 1;
                }
                if let Err(err) = twilight_validate::command::command(definition) {
                    panic!("/{} doesn't fit: {err}", definition.name);
                }
                assert!(
                    names.insert(definition.name.clone()),
                    "two commands are called {}",
                    definition.name
                );
                let wants_suggestions =
                    format!("{:?}", definition.options).contains("autocomplete: Some(true)");
                assert_eq!(
                    wants_suggestions,
                    command.autocomplete.is_some(),
                    "/{} has autocomplete options but no suggester, or the other way round",
                    definition.name
                );
            }
        }
        assert!(
            message_commands <= 5,
            "Discord allows at most 5 global Message context-menu commands, found {message_commands}"
        );
    }
}
