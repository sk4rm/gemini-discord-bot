use std::collections::HashMap;
use std::env;
use std::sync::Arc;

use serenity::all::{
    ButtonStyle, ChannelId, CommandOptionType, Context, CreateActionRow, CreateButton,
    CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, EditMessage, EventHandler, GatewayIntents,
    Interaction, Message, Ready, ResolvedValue, UserId,
};
use serenity::async_trait;
use serenity::prelude::TypeMapKey;
use serenity::Client;

use rig::completion::Prompt;
use rig::prelude::*;
use rig::providers::gemini;
use tokio::sync::Mutex;

// --- Data Structures for Ranking ---

const MAX_COMPARISONS: usize = 15; // Limit comparisons to prevent fatigue

#[derive(Clone, Debug)]
struct Tier {
    // We don't name tiers (e.g. S, A) internally, just order them 0..N
    // Tier 0 is the "Best" tier.
    items: Vec<String>,
}

#[derive(Clone, Debug)]
struct SortingSession {
    // Items waiting to be ranked
    queue: Vec<String>,
    // Items grouped into tiers (0 is best)
    tiers: Vec<Tier>,
    // Items skipped or remaining after limit reached
    unranked: Vec<String>,

    // Current state
    current_item: Option<String>,
    // Binary Search range [low, high] over the tiers
    search_low: usize,
    search_high: usize,

    // Stats
    comparison_count: usize,
}

struct RankingManager;

impl TypeMapKey for RankingManager {
    type Value = Arc<Mutex<HashMap<(ChannelId, UserId), SortingSession>>>;
}

// --- Handler ---

struct Handler;

impl Handler {
    /// Advances the ranking logic state machine
    async fn advance_ranking(
        ctx: &Context,
        channel_id: ChannelId,
        user_id: UserId,
        msg_to_edit: Option<&mut Message>,
    ) {
        let data = ctx.data.read().await;
        let manager = data
            .get::<RankingManager>()
            .expect("RankingManager not initialized")
            .clone();

        let mut session_guard = manager.lock().await;
        let session = match session_guard.get_mut(&(channel_id, user_id)) {
            Some(s) => s,
            None => return,
        };

        // LOOP: Get next valid comparison or finish
        loop {
            // 1. Check if we have an active item to place
            if let Some(item) = &session.current_item {
                // CHECK LIMIT: If too many comparisons, abort ranking for remaining
                if session.comparison_count >= MAX_COMPARISONS {
                    session.unranked.push(item.clone());
                    session.unranked.extend(session.queue.drain(..));
                    session.current_item = None;
                    continue; // Loop will hit finish block
                }

                // If Tiers are empty, just place the first item
                if session.tiers.is_empty() {
                    session.tiers.push(Tier {
                        items: vec![item.clone()],
                    });
                    session.current_item = None;
                    continue;
                }

                // If Binary Search is finished (low > high)
                if session.search_low > session.search_high {
                    // Insert at 'low' index
                    if session.search_low >= session.tiers.len() {
                        // Worse than everything -> New bottom tier
                        session.tiers.push(Tier {
                            items: vec![item.clone()],
                        });
                    } else {
                        // Insert new tier at position
                        session.tiers.insert(
                            session.search_low,
                            Tier {
                                items: vec![item.clone()],
                            },
                        );
                    }
                    session.current_item = None;
                    continue;
                }

                // PREPARE COMPARISON
                // Pivot is the first item of the middle tier
                let mid = (session.search_low + session.search_high) / 2;
                let pivot = session.tiers[mid].items[0].clone();
                let item_name = item.clone();

                // UI Construction
                let btn_better = CreateButton::new("rank_better")
                    .label(format!("Better than {}", pivot))
                    .style(ButtonStyle::Success); // Green for "Better" (Higher Tier)

                let btn_worse = CreateButton::new("rank_worse")
                    .label(format!("Worse than {}", pivot))
                    .style(ButtonStyle::Danger); // Red for "Worse" (Lower Tier)

                let btn_same = CreateButton::new("rank_same")
                    .label("Same Tier")
                    .style(ButtonStyle::Primary); // Blue

                let btn_dk = CreateButton::new("rank_dk")
                    .label("Don't Know / Skip")
                    .style(ButtonStyle::Secondary); // Grey

                let action_row =
                    CreateActionRow::Buttons(vec![btn_better, btn_worse, btn_same, btn_dk]);

                let text = format!(
                    "**Ranking: {}**\nComparison #{} (Limit {})\n\nIs **{}** better or worse than **{}**?", 
                    item_name, session.comparison_count + 1, MAX_COMPARISONS, item_name, pivot
                );

                if let Some(msg) = msg_to_edit {
                    let builder = EditMessage::new()
                        .content(&text)
                        .components(vec![action_row]);
                    let _ = msg.edit(&ctx.http, builder).await;
                } else {
                    let builder = CreateMessage::new()
                        .content(&text)
                        .components(vec![action_row]);
                    let _ = channel_id.send_message(&ctx.http, builder).await;
                }
                return; // Wait for user interaction
            }

            // 2. No current item, pop from queue
            if let Some(next_item) = session.queue.pop() {
                session.current_item = Some(next_item);
                // Reset Binary Search range
                session.search_low = 0;
                session.search_high = if session.tiers.is_empty() {
                    0
                } else {
                    session.tiers.len() - 1
                };
                continue;
            }

            // 3. Queue empty, Finish
            let mut result_text = String::from("**Ranking Complete!**\n\n");

            for (i, tier) in session.tiers.iter().enumerate() {
                // Tier labels: S, A, B, C... or just Tier 1, 2...
                let tier_label = match i {
                    0 => "S",
                    1 => "A",
                    2 => "B",
                    3 => "C",
                    4 => "D",
                    _ => "F",
                };
                let items_str = tier.items.join(", ");
                result_text.push_str(&format!("**Tier {}**: {}\n", tier_label, items_str));
            }

            if !session.unranked.is_empty() {
                result_text.push_str(&format!("\n**Unranked**: {}", session.unranked.join(", ")));
            }

            if let Some(msg) = msg_to_edit {
                let builder = EditMessage::new().content(&result_text).components(vec![]);
                let _ = msg.edit(&ctx.http, builder).await;
            } else {
                let builder = CreateMessage::new().content(&result_text);
                let _ = channel_id.send_message(&ctx.http, builder).await;
            }

            session_guard.remove(&(channel_id, user_id));
            return;
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        println!("{} is connected!", ready.user.name);

        // Register Slash Command
        let command = CreateCommand::new("rank")
            .description("Rank a list of items into Tiers")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "items",
                    "The items to rank, separated by commas",
                )
                .required(true),
            );

        // Registering global commands can take up to 1 hour to propagate.
        // For immediate testing, register to a specific guild if needed.
        let _ = ctx.http.create_global_command(&command).await;
        println!("Global command /rank registered.");
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(command) => {
                if command.data.name == "rank" {
                    let mut items = Vec::new();
                    // Parse options
                    if let Some(option) = command.data.options().first() {
                        if let ResolvedValue::String(s) = option.value {
                            items = s
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                        }
                    }

                    if items.len() < 2 {
                        let _ = command
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content("Please provide at least 2 items.")
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                        return;
                    }

                    // Initialize Session
                    let session = SortingSession {
                        queue: items,
                        tiers: Vec::new(),
                        unranked: Vec::new(),
                        current_item: None,
                        search_low: 0,
                        search_high: 0,
                        comparison_count: 0,
                    };

                    {
                        let data = ctx.data.read().await;
                        let manager = data
                            .get::<RankingManager>()
                            .expect("Manager missing")
                            .clone();
                        let mut map = manager.lock().await;
                        map.insert((command.channel_id, command.user.id), session);
                    }

                    // Acknowledge and Start
                    let _ = command
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("Starting Ranking Session..."),
                            ),
                        )
                        .await;

                    // Get the response message to edit
                    if let Ok(mut msg) = command.get_response(&ctx.http).await {
                        Self::advance_ranking(
                            &ctx,
                            command.channel_id,
                            command.user.id,
                            Some(&mut msg),
                        )
                        .await;
                    }
                }
            }
            Interaction::Component(mut comp) => {
                let user_id = comp.user.id;
                let channel_id = comp.channel_id;
                let custom_id = comp.data.custom_id.as_str();

                if custom_id.starts_with("rank_") {
                    let data = ctx.data.read().await;
                    let manager = data
                        .get::<RankingManager>()
                        .expect("Manager missing")
                        .clone();
                    let mut session_guard = manager.lock().await;

                    if let Some(session) = session_guard.get_mut(&(channel_id, user_id)) {
                        // Increase comparison count
                        session.comparison_count += 1;

                        match custom_id {
                            "rank_better" => {
                                // Item is better than current Tier (pivot)
                                // We want to look at lower indices (0 is best)
                                // Standard Binary Search: high = mid - 1
                                let mid = (session.search_low + session.search_high) / 2;
                                if mid == 0 {
                                    // Can't go better than 0, so insert at 0
                                    if let Some(item) = session.current_item.take() {
                                        session.tiers.insert(0, Tier { items: vec![item] });
                                    }
                                } else {
                                    session.search_high = mid - 1;
                                }
                            }
                            "rank_worse" => {
                                // Item is worse than current Tier
                                // Look at higher indices
                                // Standard Binary Search: low = mid + 1
                                let mid = (session.search_low + session.search_high) / 2;
                                session.search_low = mid + 1;
                            }
                            "rank_same" => {
                                // Item belongs in this Tier
                                let mid = (session.search_low + session.search_high) / 2;
                                if let Some(item) = session.current_item.take() {
                                    session.tiers[mid].items.push(item);
                                }
                            }
                            "rank_dk" => {
                                // Don't Know / Skip
                                if let Some(item) = session.current_item.take() {
                                    session.unranked.push(item);
                                }
                            }
                            _ => {}
                        }
                    } else {
                        // Session missing
                        let _ = comp
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content("Session expired.")
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                        return;
                    }

                    drop(session_guard);

                    // Acknowledge interaction (UpdateMessage)
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new(),
                            ),
                        )
                        .await;

                    // Advance
                    Self::advance_ranking(&ctx, channel_id, user_id, Some(&mut comp.message)).await;
                }
            }
            _ => {}
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }

        // Gemini Chat Logic (Preserved)
        let mention = format!("<@{}>", ctx.cache.current_user().id);
        if msg.content.contains(mention.as_str()) {
            let gemini_client = gemini::Client::from_env();
            let agent = gemini_client
                .agent(gemini::completion::GEMINI_2_5_FLASH)
                .preamble("Answer concisely, directly and clearly.")
                .build();

            let prompt = msg.content.replace(mention.as_str(), "");
            let response = match agent.prompt(prompt).await {
                Ok(response) => response,
                Err(why) => return println!("Error prompting Gemini: {why:?}."),
            };

            let mut chunk = String::new();
            for char in response.chars() {
                chunk.push(char);
                if chunk.len() >= 2000 {
                    if let Err(why) = msg.reply(&ctx.http, chunk.as_str()).await {
                        println!("Error sending message: {why:?}.");
                        break;
                    }
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                msg.reply(&ctx.http, chunk.as_str()).await.ok();
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let token = env::var("DISCORD_TOKEN").expect("DISCORD_TOKEN environment variable not set.");

    // Initialize global state for ranking sessions
    let ranking_manager = Arc::new(Mutex::new(HashMap::new()));

    let intents = GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;

    let mut client = Client::builder(&token, intents)
        .event_handler(Handler)
        .await
        .expect("Error creating client.");

    {
        let mut data = client.data.write().await;
        data.insert::<RankingManager>(ranking_manager);
    }

    if let Err(why) = client.start().await {
        println!("Client error: {why:?}.");
    }
}
