//! Games: the `/games` command and the games under it. Discord gives a command's
//! subcommands to one handler, so the games share this feature, and its settings and gate
//! (`[features.games]`).
//!
//! - `who_said_it/`: `/games whosaidit`, guessing who wrote old messages from the server
//! - `hunger_games/`: `/games hungergames`, a battle royale between members that Vivy writes,
//!   and `/games leaderboard`, its wins and kills
//! - `jenga/`: `/games jenga`, 3D MuJoCo persistent wooden Jenga tower (Components V2)
//! - `connect4/`: `/games connect4`, 7×6 Connect 4 (vs Vivy AI or 1v1 PvP, Components V2)
//! - `sources.rs`: which channels games may take quotes from
//! - `quotes.rs`: reading channel history and cleaning messages into quotes
//!
//! Each game's buttons start with `games:<game>:`, and `on_component` hands a press to its
//! game.

mod connect4;
mod hunger_games;
mod jenga;
mod quotes;
mod sources;
mod who_said_it;

use async_trait::async_trait;
use serde::Deserialize;
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use crate::core::{BotCtx, Command, CommandCtx, ComponentInteraction, Feature, Result};

/// All SQL migrations owned by the `games` feature.
/// Migrations 1–4 belong to Hunger Games (shipped; never edit); migration 5 adds Connect 4
/// stats; migration 6 adds Jenga stats.
const MIGRATIONS: &[&str] = &[
    hunger_games::MIGRATIONS[0],
    hunger_games::MIGRATIONS[1],
    hunger_games::MIGRATIONS[2],
    hunger_games::MIGRATIONS[3],
    connect4::MIGRATION,
    jenga::MIGRATION,
];

/// `[features.games]` settings: one table per game.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `[features.games.who_said_it]`
    pub who_said_it: who_said_it::Settings,
    /// `[features.games.hunger_games]`
    pub hunger_games: hunger_games::Settings,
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
        MIGRATIONS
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
        if let Some(action) = action.strip_prefix("jenga:") {
            return jenga::on_component(ctx, interaction, action).await;
        }
        if let Some(action) = action.strip_prefix("c4:") {
            return connect4::on_component(ctx, interaction, action).await;
        }
        Ok(())
    }
}

/// Which game's leaderboard to view or reset.
#[derive(CommandOption, CreateOption, Clone, Copy, Debug)]
pub enum LeaderboardGame {
    #[option(name = "Hunger Games", value = "hungergames")]
    HungerGames,
    #[option(name = "Connect 4", value = "connect4")]
    Connect4,
    #[option(name = "Jenga", value = "jenga")]
    Jenga,
}

/// `/games leaderboard`
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "leaderboard",
    desc = "Show a game's leaderboard or one member's record in this server"
)]
pub struct Leaderboard {
    /// Which game's leaderboard to show
    pub game: LeaderboardGame,
    /// Show one member's record instead
    pub member: Option<Id<UserMarker>>,
}

/// `/games resetleaderboard`
#[derive(CommandModel, CreateCommand)]
#[command(
    name = "resetleaderboard",
    desc = "Start a game's leaderboard over in this server (admins)"
)]
pub struct ResetLeaderboard {
    /// Which game's leaderboard to reset
    pub game: LeaderboardGame,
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
    Leaderboard(Leaderboard),
    #[command(name = "resetleaderboard")]
    ResetLeaderboard(ResetLeaderboard),
    #[command(name = "jenga")]
    Jenga(jenga::Jenga),
    #[command(name = "connect4")]
    Connect4(connect4::Connect4),
}

pub fn games() -> Command {
    Command::slash::<GamesCommand>(|ctx| Box::pin(run(ctx)))
}

async fn run(ctx: CommandCtx) -> Result<()> {
    match ctx.parse::<GamesCommand>()? {
        GamesCommand::WhoSaidIt(args) => who_said_it::who_said_it(&ctx, args).await,
        GamesCommand::HungerGames(_) => hunger_games::hunger_games(&ctx).await,
        GamesCommand::Leaderboard(args) => match args.game {
            LeaderboardGame::HungerGames => hunger_games::leaderboard(&ctx, args.member).await,
            LeaderboardGame::Connect4 => connect4::leaderboard(&ctx, args.member).await,
            LeaderboardGame::Jenga => jenga::leaderboard(&ctx, args.member).await,
        },
        // Admin commands answer privately.
        GamesCommand::ResetLeaderboard(args) => {
            let eph = ctx.ephemeral();
            match args.game {
                LeaderboardGame::HungerGames => hunger_games::reset_leaderboard(&eph).await,
                LeaderboardGame::Connect4 => connect4::reset_leaderboard(&eph).await,
                LeaderboardGame::Jenga => jenga::reset_leaderboard(&eph).await,
            }
        }
        GamesCommand::Jenga(args) => jenga::jenga(&ctx, args).await,
        GamesCommand::Connect4(args) => connect4::connect4(&ctx, args).await,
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
