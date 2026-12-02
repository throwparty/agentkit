use xilem::style::Style as _;
use xilem::view::{Axis, FlexSpacer, flex, flex_row, label, portal, text_button, text_input};
use xilem::winit::error::EventLoopError;
use xilem::{Color, EventLoop, WidgetView, WindowOptions, Xilem};

#[derive(Clone)]
struct Message {
    author: String,
    time: String,
    body: String,
}

#[derive(Clone)]
struct Conversation {
    name: String,
    messages: Vec<Message>,
}

struct App {
    conversations: Vec<Conversation>,
    selected: usize,
    draft: String,
    bubbles: bool,
    dark: bool,
    settings: bool,
}

fn msg(author: &str, time: &str, body: &str) -> Message {
    Message {
        author: author.into(),
        time: time.into(),
        body: body.into(),
    }
}

fn next_minute(time: &str) -> String {
    let (h, m) = time.split_once(':').expect("HH:MM");
    let total = h.parse::<u32>().expect("hours") * 60 + m.parse::<u32>().expect("minutes") + 1;
    format!("{:02}:{:02}", total / 60 % 24, total % 60)
}

impl App {
    fn new() -> Self {
        let scenario = std::env::var("POC_SCENARIO").unwrap_or_default();
        Self {
            conversations: vec![
                Conversation {
                    name: "Ada Lovelace".into(),
                    messages: vec![
                        msg(
                            "Ada Lovelace",
                            "09:12",
                            "The analytical engine has no pretensions whatever to originate anything.",
                        ),
                        msg(
                            "You",
                            "09:15",
                            "That is the point I keep making about the note G loop.",
                        ),
                        msg(
                            "Ada Lovelace",
                            "09:18",
                            "Agreed. Shall we put the diagram in the appendix?",
                        ),
                    ],
                },
                Conversation {
                    name: "Grace Hopper".into(),
                    messages: vec![
                        msg(
                            "Grace Hopper",
                            "09:03",
                            "The compiler should refuse a branch with no destination.",
                        ),
                        msg(
                            "You",
                            "09:07",
                            "Then we need a diagnostic that names the line.",
                        ),
                        msg("Grace Hopper", "09:09", "I will write the wording tonight."),
                    ],
                },
                Conversation {
                    name: "Alan Turing".into(),
                    messages: vec![
                        msg(
                            "Alan Turing",
                            "09:00",
                            "I can define a machine that never halts, and one that cannot say so.",
                        ),
                        msg("You", "09:04", "Show me the encoding."),
                        msg("Alan Turing", "09:06", "Paper first, then the tape."),
                        msg(
                            "Alan Turing",
                            "09:21",
                            "The appendix has the tape alphabet.",
                        ),
                    ],
                },
                Conversation {
                    name: "Katherine Johnson".into(),
                    messages: vec![
                        msg(
                            "Katherine Johnson",
                            "09:02",
                            "Trajectory checked twice. It holds.",
                        ),
                        msg("You", "09:05", "Both runs agree?"),
                        msg("Katherine Johnson", "09:08", "To the second decimal."),
                    ],
                },
            ],
            selected: if scenario.contains("select") { 2 } else { 0 },
            draft: String::new(),
            bubbles: !scenario.contains("flat"),
            dark: scenario.contains("dark"),
            settings: scenario.contains("settings"),
        }
    }

    fn submit(&mut self) {
        let text = self.draft.trim().to_string();
        if text.is_empty() {
            return;
        }
        let time = next_minute(
            &self.conversations[self.selected]
                .messages
                .last()
                .map(|m| m.time.clone())
                .unwrap_or_else(|| "09:00".into()),
        );
        self.conversations[self.selected]
            .messages
            .push(msg("You", &time, &text));
        self.draft.clear();
    }
}

fn colors(dark: bool) -> (Color, Color, Color, Color) {
    if dark {
        (
            Color::from_rgb8(0x18, 0x18, 0x1b),
            Color::from_rgb8(0x27, 0x27, 0x2a),
            Color::from_rgb8(0x3f, 0x3f, 0x46),
            Color::from_rgb8(0xe4, 0xe4, 0xe7),
        )
    } else {
        (
            Color::from_rgb8(0xf7, 0xf7, 0xfa),
            Color::from_rgb8(0xff, 0xff, 0xff),
            Color::from_rgb8(0xd6, 0xde, 0xec),
            Color::from_rgb8(0x18, 0x18, 0x1b),
        )
    }
}

fn app_logic(state: &mut App) -> impl WidgetView<App> + use<> {
    let (bg, pane, bubble, fg) = colors(state.dark);

    let selection = flex(
        Axis::Horizontal,
        state
            .conversations
            .iter()
            .enumerate()
            .map(|(index, conversation)| {
                text_button(conversation.name.clone(), move |state: &mut App| {
                    state.selected = index;
                })
                .boxed()
            })
            .collect::<Vec<_>>(),
    )
    .padding(8.0);

    let header = flex(
        Axis::Horizontal,
        (
            label(state.conversations[state.selected].name.clone())
                .text_size(20.0)
                .color(fg)
                .boxed(),
            text_button("Settings", |state: &mut App| {
                state.settings = !state.settings
            })
            .boxed(),
        ),
    )
    .padding(8.0);

    let messages = state.conversations[state.selected]
        .messages
        .clone()
        .into_iter()
        .map(|message| {
            let from_you = message.author == "You";
            let block = flex(
                Axis::Vertical,
                (
                    label(message.body.clone())
                        .text_size(14.0)
                        .color(fg)
                        .boxed(),
                    label(format!("{} {}", message.author, message.time))
                        .text_size(10.0)
                        .color(Color::from_rgb8(0x8a, 0x8a, 0x94))
                        .boxed(),
                ),
            )
            .padding(6.0)
            .corner_radius(8.0)
            .background_color(if !state.bubbles {
                bg
            } else if from_you {
                if state.dark {
                    Color::from_rgb8(0x2c, 0x4c, 0x74)
                } else {
                    Color::from_rgb8(0xc4, 0xd8, 0xf6)
                }
            } else {
                bubble
            });

            if state.bubbles && from_you {
                flex_row((FlexSpacer::Flex(1.0), block.boxed())).boxed()
            } else {
                flex_row((block.boxed(), FlexSpacer::Flex(1.0))).boxed()
            }
        })
        .collect::<Vec<_>>();

    let transcript = portal(flex(Axis::Vertical, messages)).boxed();

    let settings = state.settings.then(|| {
        flex(
            Axis::Vertical,
            (
                label("Settings").text_size(16.0).color(fg).boxed(),
                text_button(
                    format!(
                        "[{}] Message bubbles",
                        if state.bubbles { "x" } else { " " }
                    ),
                    |state: &mut App| state.bubbles = !state.bubbles,
                )
                .boxed(),
                text_button(
                    format!("[{}] Dark mode", if state.dark { "x" } else { " " }),
                    |state: &mut App| state.dark = !state.dark,
                )
                .boxed(),
                text_button("Close", |state: &mut App| state.settings = false).boxed(),
            ),
        )
        .background_color(pane)
        .padding(10.0)
        .boxed()
    });

    let composer = flex(
        Axis::Horizontal,
        (
            text_input(state.draft.clone(), |state: &mut App, text| {
                state.draft = text;
            })
            .on_enter(|state: &mut App, _| state.submit())
            .boxed(),
            text_button("Send", |state: &mut App| state.submit()).boxed(),
        ),
    )
    .padding(8.0);

    flex(
        Axis::Vertical,
        (selection, header, transcript, settings, composer),
    )
    .background_color(bg)
}

fn main() -> Result<(), EventLoopError> {
    let app = Xilem::new_simple(
        App::new(),
        app_logic,
        WindowOptions::new("Messaging (xilem)"),
    );
    app.run_in(EventLoop::with_user_event())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_minute_rolls_over() {
        assert_eq!(next_minute("09:59"), "10:00");
    }

    #[test]
    fn fixture_is_fixed() {
        let app = App::new();
        assert_eq!(app.conversations.len(), 4);
        assert_eq!(app.conversations[2].messages.len(), 4);
    }
}
