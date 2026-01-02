use std::collections::HashMap;
use std::env;
use std::sync::Arc;

use serenity::all::{
    ButtonStyle, ChannelId, Context, CreateActionRow, CreateButton, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, EditMessage, EventHandler, GatewayIntents,
    Interaction, Message, Ready, UserId,
};
use serenity::async_trait;
use serenity::prelude::TypeMapKey;
use serenity::Client;

use rig::completion::Prompt;
use rig::prelude::*;
use rig::providers::gemini;
use tokio::sync::Mutex;

// --- Data Structures for Ranking ---

#[derive(Clone, Debug)]
struct PartitionState {
    low: usize,
    high: usize,
    pivot_idx: usize,
    i: usize, // Index of smaller element
    j: usize, // Current traversal index
}

#[derive(Clone, Debug)]
struct SortingSession {
    items: Vec<String>,
    // Stack of ranges to sort (low, high)
    stack: Vec<(usize, usize)>,
    // Current state of the partitioning process
    current_partition: Option<PartitionState>,
}

struct RankingManager;

impl TypeMapKey for RankingManager {
    type Value = Arc<Mutex<HashMap<(ChannelId, UserId), SortingSession>>>;
}

// --- Handler ---

struct Handler;

impl Handler {
    /// The core logic engine for the Interactive QuickSort
    async fn advance_sorting(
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

        // Scope to hold the lock only while modifying state
        let mut session_guard = manager.lock().await;
        let session = match session_guard.get_mut(&(channel_id, user_id)) {
            Some(s) => s,
            None => return, // Session might have been cancelled
        };

        loop {
            // 1. Check if we are currently inside a partition loop (iterating j)
            if let Some(state) = &mut session.current_partition {
                if state.j < state.high {
                    // COMPARISON STEP: We need user input.
                    // Compare items[j] vs items[pivot]
                    let item_j = session.items[state.j].clone();
                    let item_pivot = session.items[state.pivot_idx].clone();

                    let btn_a_id = "rank_choice_a";
                    let btn_b_id = "rank_choice_b";

                    let button_a = CreateButton::new(btn_a_id)
                        .label(&item_j)
                        .style(ButtonStyle::Primary);

                    let button_b = CreateButton::new(btn_b_id)
                        .label(&item_pivot)
                        .style(ButtonStyle::Secondary);

                    // Create ActionRow
                    let action_row = CreateActionRow::Buttons(vec![button_a, button_b]);

                    let text = format!(
                        "**Ranking in progress...**\nWhich is better/higher ranked?\n1. {}\n2. {}",
                        item_j, item_pivot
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

                    // We return here to wait for the interaction event
                    return;
                } else {
                    // Partition Loop Finished for this range
                    // Swap items[i] and items[high] (pivot)
                    session.items.swap(state.i, state.high);

                    let pi = state.i;
                    let (low, high) = (state.low, state.high);

                    // Push left side to stack
                    if pi > 0 && pi - 1 > low {
                        session.stack.push((low, pi - 1));
                    }
                    // Push right side to stack
                    if pi + 1 < high {
                        session.stack.push((pi + 1, high));
                    }

                    // Clear current partition to trigger fetching next from stack
                    session.current_partition = None;
                }
            }

            // 2. If no current partition, pop from stack
            if session.current_partition.is_none() {
                if let Some((low, high)) = session.stack.pop() {
                    // Initialize new partition
                    // We use 'high' as the pivot standard approach
                    session.current_partition = Some(PartitionState {
                        low,
                        high,
                        pivot_idx: high,
                        i: low,
                        j: low,
                    });
                    // Loop continues immediately to process this new partition
                } else {
                    // Stack empty: Sorting Complete!
                    let result_list = session
                        .items
                        .iter()
                        .enumerate()
                        .map(|(i, name)| format!("{}. {}", i + 1, name))
                        .collect::<Vec<_>>()
                        .join("\n");

                    let final_text = format!("**Ranking Complete!**\n\n{}", result_list);

                    if let Some(msg) = msg_to_edit {
                        // Remove buttons, show result
                        let builder = EditMessage::new().content(&final_text).components(vec![]);
                        let _ = msg.edit(&ctx.http, builder).await;
                    } else {
                        let builder = CreateMessage::new().content(&final_text);
                        let _ = channel_id.send_message(&ctx.http, builder).await;
                    }

                    // Clean up session
                    session_guard.remove(&(channel_id, user_id));
                    return;
                }
            }
        }
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _: Context, ready: Ready) {
        println!("{} is connected!", ready.user.name);
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        if let Interaction::Component(mut comp) = interaction {
            let user_id = comp.user.id;
            let channel_id = comp.channel_id;

            // Identify if this is a ranking interaction
            if comp.data.custom_id == "rank_choice_a" || comp.data.custom_id == "rank_choice_b" {
                let data = ctx.data.read().await;
                let manager = data
                    .get::<RankingManager>()
                    .expect("RankingManager missing")
                    .clone();
                let mut session_guard = manager.lock().await;

                if let Some(session) = session_guard.get_mut(&(channel_id, user_id)) {
                    if let Some(state) = &mut session.current_partition {
                        // LOGIC: User wants to sort Best to Worst (Descending).
                        // If User picks Option A (items[j]): items[j] > items[pivot]. Swap.
                        // If User picks Option B (items[pivot]): items[j] < items[pivot]. Do nothing.

                        let picked_j = comp.data.custom_id == "rank_choice_a";

                        if picked_j {
                            session.items.swap(state.i, state.j);
                            state.i += 1;
                        }

                        // Always move to next item
                        state.j += 1;
                    }
                } else {
                    let resp = CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("Session expired or not found.")
                            .ephemeral(true),
                    );
                    let _ = comp.create_response(&ctx.http, resp).await;
                    return;
                }

                // Drop lock before async call to avoid deadlock
                drop(session_guard);

                // Acknowledge interaction (UpdateMessage type) to prevent "Interaction Failed"
                let resp = CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new(),
                );
                let _ = comp.create_response(&ctx.http, resp).await;

                // Continue sorting logic using the message inside the component interaction
                Self::advance_sorting(&ctx, channel_id, user_id, Some(&mut comp.message)).await;
            }
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }

        // --- Ranking Command: !rank Item 1, Item 2, Item 3 ---
        if msg.content.starts_with("!rank ") {
            let input = msg.content.trim_start_matches("!rank ");
            let items: Vec<String> = input
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();

            if items.len() < 2 {
                let _ = msg
                    .reply(
                        &ctx.http,
                        "Please provide at least 2 items separated by commas.",
                    )
                    .await;
                return;
            }

            let len = items.len();
            let session = SortingSession {
                items,
                stack: vec![(0, len - 1)],
                current_partition: None,
            };

            {
                let data = ctx.data.read().await;
                let manager = data
                    .get::<RankingManager>()
                    .expect("RankingManager missing")
                    .clone();
                let mut map = manager.lock().await;
                map.insert((msg.channel_id, msg.author.id), session);
            }

            // Start the process
            Self::advance_sorting(&ctx, msg.channel_id, msg.author.id, None).await;
            return;
        }

        // --- Existing Gemini Logic ---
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

    // Insert the shared state into the client's data
    {
        let mut data = client.data.write().await;
        data.insert::<RankingManager>(ranking_manager);
    }

    if let Err(why) = client.start().await {
        println!("Client error: {why:?}.");
    }
}
