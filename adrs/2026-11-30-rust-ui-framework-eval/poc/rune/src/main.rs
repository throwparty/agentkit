use rune::tok::{self, type_};
use rune::{AppSpec, Cx, El, ScrollSpec, TextEdit, col, el, row, text, text_input};

#[derive(Clone)]
struct Message {
    author: &'static str,
    time: &'static str,
    body: String,
}

struct Conversation {
    name: &'static str,
    messages: Vec<Message>,
}

fn msg(author: &'static str, time: &'static str, body: &str) -> Message {
    Message {
        author,
        time,
        body: body.to_string(),
    }
}

fn fixture() -> Vec<Conversation> {
    vec![
        Conversation {
            name: "Ada Lovelace",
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
            name: "Grace Hopper",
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
            name: "Alan Turing",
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
            name: "Katherine Johnson",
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
    ]
}

fn next_minute(time: &str) -> String {
    let (h, m) = time.split_once(':').expect("HH:MM");
    let total = h.parse::<u32>().expect("hours") * 60 + m.parse::<u32>().expect("minutes") + 1;
    format!("{:02}:{:02}", total / 60 % 24, total % 60)
}

fn submit(s: &mut State) {
    let text = s.draft.text.trim().to_string();
    if text.is_empty() {
        return;
    }
    let time = s.conversations[s.selected]
        .messages
        .last()
        .map(|m| next_minute(m.time))
        .unwrap_or_else(|| "09:00".to_string());
    s.conversations[s.selected].messages.push(Message {
        author: "You",
        time: &*Box::leak(time.into_boxed_str()),
        body: text,
    });
    s.draft = TextEdit::new("");
}

struct State {
    conversations: Vec<Conversation>,
    selected: usize,
    draft: TextEdit,
    bubbles: bool,
    dark: bool,
    settings: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            conversations: fixture(),
            selected: 0,
            draft: TextEdit::new(""),
            bubbles: true,
            dark: false,
            settings: false,
        }
    }
}

fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let t = tok::theme(s.dark);

    let sidebar = col()
        .w(260.0)
        .h_full()
        .gap(8.0)
        .padding(10.0)
        .fill(t.card)
        .child(text("Conversations").font(type_::TITLE).color(t.text))
        .child(
            col()
                .gap(4.0)
                .w_full()
                .children(
                    s.conversations
                        .iter()
                        .enumerate()
                        .map(|(index, conversation)| {
                            let selected = index == s.selected;
                            let preview = conversation
                                .messages
                                .last()
                                .map(|m| m.body.clone())
                                .unwrap_or_default();
                            col()
                                .key(format!("conv-{index}"))
                                .w_full()
                                .gap(2.0)
                                .padding(8.0)
                                .radius(6.0)
                                .fill(if selected { t.card_border } else { t.card })
                                .child(text(conversation.name).color(t.text))
                                .child(text(preview).font(type_::LABEL).color(t.text_secondary))
                                .on_press(move |s: &mut State| s.selected = index)
                        }),
                ),
        );

    let header = row()
        .w_full()
        .justify_between()
        .padding(10.0)
        .child(
            text(s.conversations[s.selected].name)
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text("Settings")
                .key("settings-button")
                .padding(6.0)
                .radius(6.0)
                .fill(t.card)
                .color(t.text)
                .on_press(|s: &mut State| s.settings = !s.settings),
        );

    let messages = col()
        .gap(8.0)
        .w_full()
        .scroll(ScrollSpec::stick_bottom())
        .children(
            s.conversations[s.selected]
                .messages
                .iter()
                .map(|message| {
                    let from_you = message.author == "You";
                    let bubble = col()
                        .gap(2.0)
                        .padding(8.0)
                        .radius(8.0)
                        .fill(if s.bubbles {
                            if from_you {
                                tok::accent(0, s.dark)
                            } else {
                                t.card
                            }
                        } else {
                            t.bg
                        })
                        .child(text(message.body.as_str()).color(t.text))
                        .child(
                            text(format!("{} {}", message.author, message.time))
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        );

                    if s.bubbles && from_you {
                        row().w_full().child(el().grow(1.0)).child(bubble)
                    } else {
                        row().w_full().child(bubble).child(el().grow(1.0))
                    }
                })
                .collect::<Vec<_>>(),
        );

    let settings = s
        .settings
        .then(|| {
            col()
                .key("settings")
                .gap(10.0)
                .padding(12.0)
                .radius(10.0)
                .fill(t.card)
                .child(text("Settings").font(type_::TITLE).color(t.text))
                .child(
                    el().key("bubbles")
                        .role("switch")
                        .label("Message bubbles")
                        .checked(s.bubbles)
                        .focusable(true)
                        .size(42.0, 22.0)
                        .radius(11.0)
                        .fill(if s.bubbles {
                            tok::accent(0, s.dark)
                        } else {
                            t.control_off
                        })
                        .on_press(|s: &mut State| s.bubbles = !s.bubbles),
                )
                .child(
                    el().key("dark")
                        .role("switch")
                        .label("Dark mode")
                        .checked(s.dark)
                        .focusable(true)
                        .size(42.0, 22.0)
                        .radius(11.0)
                        .fill(if s.dark {
                            tok::accent(0, s.dark)
                        } else {
                            t.control_off
                        })
                        .on_press(|s: &mut State| s.dark = !s.dark),
                )
        })
        .unwrap_or_else(|| el().key("no-settings"));

    let composer = row()
        .w_full()
        .gap(8.0)
        .padding(10.0)
        .child(
            text_input(&s.draft, type_::BODY)
                .key("composer")
                .single_line()
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.draft)
                .on_submit(|s: &mut State, _| submit(s)),
        )
        .child(
            text("Send")
                .key("send")
                .padding(8.0)
                .radius(6.0)
                .fill(tok::accent(0, s.dark))
                .color(t.text)
                .on_press(submit),
        );

    col().w_full().h_full().fill(t.bg).child(
        row().w_full().h_full().child(sidebar).child(
            col()
                .grow(1.0)
                .h_full()
                .child(header)
                .child(messages)
                .child(settings)
                .child(composer),
        ),
    )
}

fn main() {
    rune::run(AppSpec::<State> {
        scenes: &[
            ("flat", |s: &mut State| s.bubbles = false),
            ("dark", |s: &mut State| s.dark = true),
            ("settings", |s: &mut State| s.settings = true),
        ],
        ..AppSpec::new("Messaging (Rune)", (960.0, 640.0), State::default, view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn runtime() -> Runtime<State> {
        let env = Env {
            system_dark: false,
            scale: 1.0,
        };
        Runtime::new(State::default(), view, (960.0, 640.0), env)
    }

    #[test]
    fn clicking_a_conversation_selects_it() {
        let mut rt = runtime();
        rt.frame(0.0);
        let (x, y) = rt.find("conv-2").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected, 2);
    }

    #[test]
    fn the_settings_switch_flips_bubbles() {
        let mut rt = runtime();
        rt.frame(0.0);
        let (x, y) = rt.find("settings-button").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.settings);

        let (x, y) = rt.find("bubbles").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.bubbles);
    }

    #[test]
    fn submitting_appends_and_clears() {
        let mut rt = runtime();
        rt.frame(0.0);
        rt.state.draft = TextEdit::new("Test message 1");
        submit(&mut rt.state);
        assert_eq!(
            rt.state.conversations[0].messages.last().unwrap().body,
            "Test message 1"
        );
        assert!(rt.state.draft.text.is_empty());
    }

    #[test]
    fn whitespace_is_refused() {
        let mut rt = runtime();
        rt.frame(0.0);
        rt.state.draft = TextEdit::new("   ");
        let before = rt.state.conversations[0].messages.len();
        submit(&mut rt.state);
        assert_eq!(rt.state.conversations[0].messages.len(), before);
    }

    #[test]
    fn next_minute_rolls_over() {
        assert_eq!(next_minute("09:59"), "10:00");
    }
}
