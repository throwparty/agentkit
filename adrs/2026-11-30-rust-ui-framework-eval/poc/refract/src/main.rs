use refract::prelude::*;

#[derive(Clone, PartialEq)]
struct Message {
    author: String,
    time: String,
    body: String,
}

#[derive(Clone, PartialEq)]
struct Conversation {
    name: String,
    messages: Vec<Message>,
}

#[derive(Clone, PartialEq)]
struct AppState {
    conversations: Vec<Conversation>,
    selected: usize,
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

impl Default for AppState {
    fn default() -> Self {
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
            bubbles: !scenario.contains("flat"),
            dark: scenario.contains("dark"),
            settings: scenario.contains("settings"),
        }
    }
}

fn next_minute(time: &str) -> String {
    let (h, m) = time.split_once(':').expect("HH:MM");
    let total = h.parse::<u32>().expect("hours") * 60 + m.parse::<u32>().expect("minutes") + 1;
    format!("{:02}:{:02}", total / 60 % 24, total % 60)
}

impl AppState {
    fn submit(&mut self, text: String) {
        let time = self.conversations[self.selected]
            .messages
            .last()
            .map(|m| next_minute(&m.time))
            .unwrap_or_else(|| "09:00".to_string());
        self.conversations[self.selected]
            .messages
            .push(msg("You", &time, &text));
    }

    fn palette(&self) -> (Color, Color, Color, Color) {
        if self.dark {
            (
                Color::rgb(24, 24, 27),
                Color::rgb(39, 39, 42),
                Color::rgb(63, 63, 70),
                Color::rgb(228, 228, 231),
            )
        } else {
            (
                Color::rgb(247, 247, 250),
                Color::rgb(255, 255, 255),
                Color::rgb(214, 222, 236),
                Color::rgb(24, 24, 27),
            )
        }
    }
}

const MUTED: Color = Color::rgb(138, 138, 148);

struct Messaging;

impl View for Messaging {
    fn body(&self, cx: &mut ViewContext<'_>) -> Result<impl View, ViewError> {
        let app = cx.state("app", AppState::default);
        let draft = cx.state("draft", String::new);
        let state = cx.read(&app).clone();
        let (bg, pane, bubble, fg) = state.palette();

        let conversations = state
            .conversations
            .iter()
            .enumerate()
            .map(|(index, conversation)| {
                let selected = index == state.selected;
                let binding = app.clone();
                v_stack()
                    .child(text(conversation.name.clone()).foreground(fg))
                    .child(
                        text(
                            conversation
                                .messages
                                .last()
                                .map(|m| m.body.clone())
                                .unwrap_or_default(),
                        )
                        .foreground(MUTED),
                    )
                    .gap(2.0)
                    .padding(8.0)
                    .background(if selected { bubble } else { pane })
                    .on_press(move |cx| {
                        binding.update(cx.runtime(), |s| s.selected = index);
                    })
                    .key(format!("conv-{index}"))
            })
            .collect::<Vec<_>>();

        let messages = state.conversations[state.selected]
            .messages
            .iter()
            .map(|message| {
                let from_you = message.author == "You";
                let you_fill = if state.dark {
                    Color::rgb(44, 76, 116)
                } else {
                    Color::rgb(196, 216, 246)
                };
                let fill = if !state.bubbles {
                    bg
                } else if from_you {
                    you_fill
                } else {
                    bubble
                };
                let bubble_view = v_stack()
                    .child(text(message.body.clone()).foreground(fg))
                    .child(text(format!("{} {}", message.author, message.time)).foreground(MUTED))
                    .gap(2.0)
                    .padding(8.0)
                    .radius(8.0)
                    .background(fill);
                if state.bubbles && from_you {
                    h_stack().child(spacer()).child(bubble_view)
                } else {
                    h_stack().child(bubble_view).child(spacer())
                }
            })
            .collect::<Vec<_>>();

        let settings_button = {
            let binding = app.clone();
            h_stack()
                .child(text("Settings").foreground(fg))
                .padding(6.0)
                .background(pane)
                .on_press(move |cx| {
                    binding.update(cx.runtime(), |s| s.settings = !s.settings);
                })
        };

        let mut main = v_stack()
            .child(
                h_stack()
                    .child(
                        text(state.conversations[state.selected].name.clone())
                            .foreground(fg)
                            .font_size(20.0),
                    )
                    .child(settings_button)
                    .gap(10.0),
            )
            .child(scroll_view(v_stack().children(messages).gap(6.0)).height(320.0));

        if state.settings {
            let toggle_bubbles = {
                let binding = app.clone();
                h_stack()
                    .child(
                        text(format!(
                            "[{}] Message bubbles",
                            if state.bubbles { "x" } else { " " }
                        ))
                        .foreground(fg),
                    )
                    .padding(8.0)
                    .background(bubble)
                    .on_press(move |cx| {
                        binding.update(cx.runtime(), |s| s.bubbles = !s.bubbles);
                    })
            };
            let toggle_dark = {
                let binding = app.clone();
                h_stack()
                    .child(
                        text(format!(
                            "[{}] Dark mode",
                            if state.dark { "x" } else { " " }
                        ))
                        .foreground(fg),
                    )
                    .padding(8.0)
                    .background(bubble)
                    .on_press(move |cx| {
                        binding.update(cx.runtime(), |s| s.dark = !s.dark);
                    })
            };
            let close = {
                let binding = app.clone();
                h_stack()
                    .child(text("Close").foreground(fg))
                    .padding(8.0)
                    .background(bubble)
                    .on_press(move |cx| {
                        binding.update(cx.runtime(), |s| s.settings = false);
                    })
            };
            main = main.child(
                v_stack()
                    .child(text("Settings").foreground(fg).font_size(16.0))
                    .child(toggle_bubbles)
                    .child(toggle_dark)
                    .child(close)
                    .gap(8.0)
                    .padding(12.0)
                    .background(pane)
                    .key("settings"),
            );
        }

        let main = main.gap(8.0).padding(10.0).background(bg);

        let send = {
            let binding = app.clone();
            let draft_binding = draft.clone();
            h_stack()
                .child(text("Send").foreground(Color::rgb(255, 255, 255)))
                .padding(8.0)
                .background(Color::rgb(37, 99, 235))
                .on_press(move |cx| {
                    let text = draft_binding.get(cx.runtime()).trim().to_string();
                    if text.is_empty() {
                        return;
                    }
                    binding.update(cx.runtime(), |s| s.submit(text));
                    draft_binding.set(cx.runtime(), String::new());
                })
        };

        Ok(h_stack()
            .child(
                v_stack()
                    .child(text("Conversations").foreground(fg).font_size(18.0))
                    .children(conversations)
                    .gap(4.0)
                    .padding(10.0)
                    .background(pane)
                    .width(260.0),
            )
            .child(
                v_stack()
                    .child(main)
                    .child(
                        h_stack()
                            .child(field(draft).label("Message").width(420.0))
                            .child(send)
                            .gap(8.0)
                            .padding(10.0),
                    )
                    .gap(8.0),
            )
            .gap(8.0)
            .padding(8.0)
            .background(bg))
    }
}

fn main() -> refract_native::Result<()> {
    refract_native::run(
        refract_native::NativeOptions {
            title: "Messaging (Refract)".into(),
            ..Default::default()
        },
        |_| Messaging,
    )
}
