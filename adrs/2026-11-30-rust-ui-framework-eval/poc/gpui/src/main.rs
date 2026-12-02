use gpui::{
    App, Application, Bounds, Context, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    MouseUpEvent, Render, SharedString, Window, WindowBounds, WindowOptions, actions, div,
    prelude::*, px, rgb, size,
};

actions!(messaging, [Quit]);

#[derive(Clone)]
struct Message {
    author: SharedString,
    time: SharedString,
    body: SharedString,
}

#[derive(Clone)]
struct Conversation {
    name: SharedString,
    messages: Vec<Message>,
}

fn msg(author: &str, time: &str, body: &str) -> Message {
    Message {
        author: author.to_owned().into(),
        time: time.to_owned().into(),
        body: body.to_owned().into(),
    }
}

fn fixture() -> Vec<Conversation> {
    vec![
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
    ]
}

fn next_minute(time: &str) -> String {
    let (h, m) = time.split_once(':').expect("HH:MM");
    let total = h.parse::<u32>().expect("hours") * 60 + m.parse::<u32>().expect("minutes") + 1;
    format!("{:02}:{:02}", total / 60 % 24, total % 60)
}

struct Messaging {
    conversations: Vec<Conversation>,
    selected: usize,
    input: String,
    bubbles: bool,
    dark: bool,
    settings: bool,
    focus: FocusHandle,
}

impl Messaging {
    fn select(&mut self, index: usize) {
        if index < self.conversations.len() {
            self.selected = index;
        }
    }

    fn submit(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let time = self.conversations[self.selected]
            .messages
            .last()
            .map(|m| next_minute(&m.time))
            .unwrap_or_else(|| "09:00".into());
        self.conversations[self.selected].messages.push(Message {
            author: "You".into(),
            time: time.to_owned().into(),
            body: text.into(),
        });
        self.input.clear();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control;

        if ctrl {
            match key {
                "1" => self.select(0),
                "2" => self.select(1),
                "3" => self.select(2),
                "4" => self.select(3),
                "b" => self.bubbles = !self.bubbles,
                "t" => self.dark = !self.dark,
                "," => self.settings = !self.settings,
                _ => {}
            }
            cx.notify();
            return;
        }

        match key {
            "enter" => self.submit(),
            "escape" => self.settings = false,
            "backspace" => {
                self.input.pop();
            }
            "space" => self.input.push(' '),
            _ => {
                if let Some(text) = event.keystroke.key_char.as_ref() {
                    self.input.push_str(text);
                }
            }
        }
        cx.notify();
    }

    fn on_reset(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.input.clear();
        cx.notify();
    }
}

impl Focusable for Messaging {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn colors(dark: bool) -> (u32, u32, u32, u32) {
    if dark {
        (0x18181b, 0x27272a, 0x3f3f46, 0xe4e4e7)
    } else {
        (0xf7f7fa, 0xffffff, 0xd6deec, 0x18181b)
    }
}

fn you_bubble(dark: bool) -> u32 {
    if dark { 0x2c4c74 } else { 0xc4d8f6 }
}

impl Render for Messaging {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (bg, pane, bubble, fg) = colors(self.dark);

        let sidebar = div()
            .id("sidebar")
            .flex()
            .flex_col()
            .w(px(260.))
            .h_full()
            .bg(rgb(pane))
            .border_r_1()
            .border_color(rgb(bubble))
            .p_3()
            .gap_2()
            .child(div().text_xl().text_color(rgb(fg)).child("Conversations"))
            .children(
                self.conversations
                    .iter()
                    .enumerate()
                    .map(|(index, conversation)| {
                        let selected = index == self.selected;
                        div()
                            .id(index)
                            .p_2()
                            .rounded_md()
                            .bg(rgb(if selected { bubble } else { pane }))
                            .text_color(rgb(fg))
                            .child(conversation.name.clone())
                            .child(
                                div().text_sm().text_color(rgb(0x8a8a94)).child(
                                    conversation
                                        .messages
                                        .last()
                                        .map(|m| m.body.clone())
                                        .unwrap_or_else(|| SharedString::from("")),
                                ),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseUpEvent, _window, cx| {
                                    this.select(index);
                                    cx.notify();
                                }),
                            )
                    }),
            );

        let messages = self.conversations[self.selected]
            .messages
            .iter()
            .map(|message| {
                let from_you = message.author.as_ref() == "You";
                let body = div()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(if self.bubbles {
                        if from_you { you_bubble(self.dark) } else { bubble }
                    } else {
                        bg
                    }))
                    .text_color(rgb(fg))
                    .child(message.body.clone())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x8a8a94))
                            .child(format!("{} {}", message.author, message.time)),
                    );
                if self.bubbles && from_you {
                    div().flex().w_full().justify_end().child(body)
                } else {
                    div().flex().w_full().justify_start().child(body)
                }
            })
            .collect::<Vec<_>>();

        let composer = div()
            .flex()
            .flex_row()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(rgb(bubble))
            .child(
                div()
                    .flex_1()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(bubble))
                    .bg(rgb(pane))
                    .text_color(rgb(fg))
                    .child(if self.input.is_empty() {
                        "Message".to_string()
                    } else {
                        self.input.clone()
                    }),
            )
            .child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x2563eb))
                    .text_color(rgb(0xffffff))
                    .child("Send")
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseUpEvent, _window, cx| {
                            this.submit();
                            cx.notify();
                        }),
                    ),
            );

        let settings = self.settings.then(|| {
            div()
                .id("settings")
                .absolute()
                .top(px(80.))
                .left(px(320.))
                .w(px(280.))
                .p_4()
                .rounded_lg()
                .bg(rgb(pane))
                .border_1()
                .border_color(rgb(bubble))
                .text_color(rgb(fg))
                .child(div().text_lg().child("Settings"))
                .child(
                    div()
                        .py_1()
                        .child(format!(
                            "[{}] Message bubbles",
                            if self.bubbles { "x" } else { " " }
                        ))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseUpEvent, _window, cx| {
                                this.bubbles = !this.bubbles;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .py_1()
                        .child(format!("[{}] Dark mode", if self.dark { "x" } else { " " }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseUpEvent, _window, cx| {
                                this.dark = !this.dark;
                                cx.notify();
                            }),
                        ),
                )
                .child(div().mt_2().child("[ Close ]").on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _window, cx| {
                        this.settings = false;
                        cx.notify();
                    }),
                ))
        });

        div()
            .id("app")
            .key_context("Messaging")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .flex()
            .flex_row()
            .size_full()
            .bg(rgb(bg))
            .child(sidebar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .h_full()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .p_3()
                            .text_xl()
                            .text_color(rgb(fg))
                            .child(self.conversations[self.selected].name.clone())
                            .child(div().text_sm().child("[ Settings ]").on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseUpEvent, _window, cx| {
                                    this.settings = true;
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(
                        div()
                            .id("transcript")
                            .flex_1()
                            .p_3()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .overflow_y_scroll()
                            .children(messages),
                    )
                    .child(composer),
            )
            .children(settings)
            .child(
                div()
                    .absolute()
                    .bottom(px(4.))
                    .right(px(8.))
                    .text_xs()
                    .text_color(rgb(0x8a8a94))
                    .child("ctrl+1..4 select  ctrl+b bubbles  ctrl+t theme  ctrl+, settings")
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_reset)),
            )
    }
}

fn main() {
    Application::new().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(900.), px(620.)), cx);
        let handle = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                let view = cx.new(|cx| Messaging {
                    conversations: fixture(),
                    selected: 0,
                    input: String::new(),
                    bubbles: true,
                    dark: false,
                    settings: false,
                    focus: cx.focus_handle(),
                });
                let focus = view.read(cx).focus.clone();
                window.focus(&focus);
                view
            },
        );
        if let Ok(window) = handle {
            window
                .update(cx, |view, window, cx| {
                    window.focus(&view.focus);
                    cx.activate(true);
                })
                .ok();
        }
        cx.bind_keys([gpui::KeyBinding::new("ctrl-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_minute_rolls_over() {
        assert_eq!(next_minute("09:19"), "09:20");
        assert_eq!(next_minute("09:59"), "10:00");
    }

    #[test]
    fn fixture_is_fixed() {
        let conversations = fixture();
        assert_eq!(conversations.len(), 4);
        assert_eq!(conversations[2].name.as_ref(), "Alan Turing");
    }
}
