//! Games: the `/games` command and the games under it. Discord gives a command's
//! subcommands to one handler, so the games share this feature, and its settings and gate
//! (`[features.games]`).
//!
//! - `who_said_it/`: `/games whosaidit`, guessing who wrote old messages from the server
//! - `hunger_games/`: `/games hungergames`, a battle royale between members that Vivy writes,
//!   and `/games leaderboard`, its wins and kills
//! - `sumo/`: `/games sumo`, 3D MuJoCo ragdoll sumo duel or battle royale
//! - `claw/`: `/games claw`, 3D MuJoCo arcade claw machine (Components V2)
//! - `pachinko/`: `/games pachinko`, 3D MuJoCo Japanese pachinko board (Components V2)
//! - `jenga/`: `/games jenga`, 3D MuJoCo persistent wooden Jenga tower (Components V2)
//! - `sources.rs`: which channels games may take quotes from
//! - `quotes.rs`: reading channel history and cleaning messages into quotes
//!
//! Each game's buttons start with `games:<game>:`, and `on_component` hands a press to its
//! game.

mod claw;
mod hunger_games;
mod jenga;
mod pachinko;
mod quotes;
mod sources;
mod sumo;
mod who_said_it;

use async_trait::async_trait;
use serde::Deserialize;
use twilight_interactions::command::{CommandModel, CreateCommand};

use crate::core::{BotCtx, Command, CommandCtx, ComponentInteraction, Feature, Result};

/// `[features.games]` settings: one table per game.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `[features.games.who_said_it]`
    pub who_said_it: who_said_it::Settings,
    /// `[features.games.hunger_games]`
    pub hunger_games: hunger_games::Settings,
    /// `[features.games.sumo]`
    pub sumo: sumo::Settings,
    /// `[features.games.claw]`
    pub claw: claw::Settings,
    /// `[features.games.pachinko]`
    pub pachinko: pachinko::Settings,
    /// `[features.games.jenga]`
    pub jenga: jenga::Settings,
}

pub struct Games;

#[async_trait]
impl Feature for Games {
    fn name(&self) -> &'static str {
        "games"
    }

    fn commands(&self) -> Vec<Command> {
        vec![games()]
    }

    fn migrations(&self) -> &'static [&'static str] {
        hunger_games::MIGRATIONS
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if let Some(action) = action.strip_prefix("who_said_it:") {
            return who_said_it::on_component(ctx, interaction, action).await;
        }
        if action.starts_with("hunger:") {
            return hunger_games::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("sumo:") {
            return sumo::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("claw:") {
            return claw::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("pachinko:") {
            return pachinko::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("jenga:") {
            return jenga::on_component(ctx, interaction, action).await;
        }
        Ok(())
    }
}

/// `/games`: each game is a subcommand.
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "games",
    desc = "Games to play in the channel",
    contexts = "guild"
)]
pub enum GamesCommand {
    #[command(name = "whosaidit")]
    WhoSaidIt(who_said_it::WhoSaidIt),
    #[command(name = "hungergames")]
    HungerGames(hunger_games::HungerGames),
    #[command(name = "leaderboard")]
    Leaderboard(hunger_games::Leaderboard),
    #[command(name = "resetleaderboard")]
    ResetLeaderboard(hunger_games::ResetLeaderboard),
    #[command(name = "sumo")]
    Sumo(sumo::Sumo),
    #[command(name = "claw")]
    Claw(claw::Claw),
    #[command(name = "pachinko")]
    Pachinko(pachinko::Pachinko),
    #[command(name = "jenga")]
    Jenga(jenga::Jenga),
}

pub fn games() -> Command {
    Command::slash::<GamesCommand>(|ctx| Box::pin(run(ctx)))
}

async fn run(ctx: CommandCtx) -> Result<()> {
    match ctx.parse::<GamesCommand>()? {
        GamesCommand::WhoSaidIt(args) => who_said_it::who_said_it(&ctx, args).await,
        GamesCommand::HungerGames(_) => hunger_games::hunger_games(&ctx).await,
        GamesCommand::Leaderboard(args) => hunger_games::leaderboard(&ctx, args).await,
        // Admin commands answer privately.
        GamesCommand::ResetLeaderboard(_) => {
            hunger_games::reset_leaderboard(&ctx.ephemeral()).await
        }
        GamesCommand::Sumo(args) => sumo::sumo(&ctx, args).await,
        GamesCommand::Claw(args) => claw::claw(&ctx, args).await,
        GamesCommand::Pachinko(args) => pachinko::pachinko(&ctx, args).await,
        GamesCommand::Jenga(args) => jenga::jenga(&ctx, args).await,
    }
}

/// Vivy's teal, down the side of every game embed.
const COLOR: u32 = 0x2bc4b4;

/// A name with Discord's formatting characters escaped, so `_moss_` doesn't turn italic.
fn escape(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if matches!(
            c,
            '*' | '_' | '~' | '`' | '|' | '>' | '#' | '[' | ']' | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Config;

    #[test]
    fn the_example_config_sets_every_game() {
        let config = Config::parse(include_str!("../../../config.example.toml")).unwrap();
        let settings: Settings = config.feature("games").unwrap();
        assert_eq!(settings.who_said_it.rounds, 10);
        assert_eq!(settings.who_said_it.lookback_days, 365);
        assert_eq!(settings.hunger_games.max_tributes, 24);
        assert_eq!(settings.hunger_games.auto_advance_seconds, 45);
        assert_eq!(settings.hunger_games.lobby_minutes, 10);
    }

    #[test]
    fn names_keep_their_underscores() {
        assert_eq!(escape("_moss_"), "\\_moss\\_");
        assert_eq!(escape("Cherry"), "Cherry");
    }
}
