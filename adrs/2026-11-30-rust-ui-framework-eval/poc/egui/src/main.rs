use eframe::egui;

#[derive(Clone)]
struct Message {
    author: String,
    time: String,
    body: String,
}

#[derive(Clone)]
struct Conversation {
    name: &'static str,
    messages: Vec<Message>,
}

struct App {
    conversations: Vec<Conversation>,
    selected: usize,
    draft: String,
    bubbles: bool,
    dark: bool,
    settings_open: bool,
}

fn message(author: &str, time: &str, body: &str) -> Message {
    Message {
        author: author.to_string(),
        time: time.to_string(),
        body: body.to_string(),
    }
}

fn fixture() -> Vec<Conversation> {
    vec![
        Conversation {
            name: "Ada Lovelace",
            messages: vec![
                message(
                    "Ada Lovelace",
                    "09:12",
                    "The analytical engine has no pretensions whatever to originate anything.",
                ),
                message(
                    "You",
                    "09:15",
                    "That is the point I keep making about the note G loop.",
                ),
                message(
                    "Ada Lovelace",
                    "09:18",
                    "Agreed. Shall we put the diagram in the appendix?",
                ),
            ],
        },
        Conversation {
            name: "Grace Hopper",
            messages: vec![
                message(
                    "Grace Hopper",
                    "09:03",
                    "The compiler should refuse a branch with no destination.",
                ),
                message(
                    "You",
                    "09:07",
                    "Then we need a diagnostic that names the line.",
                ),
                message("Grace Hopper", "09:09", "I will write the wording tonight."),
            ],
        },
        Conversation {
            name: "Alan Turing",
            messages: vec![
                message(
                    "Alan Turing",
                    "09:00",
                    "I can define a machine that never halts, and one that cannot say so.",
                ),
                message("You", "09:04", "Show me the encoding."),
                message("Alan Turing", "09:06", "Paper first, then the tape."),
                message(
                    "Alan Turing",
                    "09:21",
                    "The appendix has the tape alphabet.",
                ),
            ],
        },
        Conversation {
            name: "Katherine Johnson",
            messages: vec![
                message(
                    "Katherine Johnson",
                    "09:02",
                    "Trajectory checked twice. It holds.",
                ),
                message("You", "09:05", "Both runs agree?"),
                message("Katherine Johnson", "09:08", "To the second decimal."),
            ],
        },
    ]
}

impl Default for App {
    fn default() -> Self {
        Self {
            conversations: fixture(),
            selected: 0,
            draft: String::new(),
            bubbles: true,
            dark: false,
            settings_open: false,
        }
    }
}

fn next_minute(time: &str) -> String {
    let (hours, minutes) = time.split_once(':').expect("HH:MM");
    let total =
        hours.parse::<u32>().expect("hours") * 60 + minutes.parse::<u32>().expect("minutes") + 1;
    format!("{:02}:{:02}", total / 60 % 24, total % 60)
}

impl App {
    fn select(&mut self, index: usize) {
        if index < self.conversations.len() {
            self.selected = index;
        }
    }

    fn selected(&self) -> &Conversation {
        &self.conversations[self.selected]
    }

    fn submit(&mut self) -> bool {
        let text = self.draft.trim().to_string();
        if text.is_empty() {
            return false;
        }
        let time = self
            .selected()
            .messages
            .last()
            .map(|m| next_minute(&m.time))
            .unwrap_or_else(|| "09:00".to_string());
        self.conversations[self.selected]
            .messages
            .push(message("You", &time, &text));
        self.draft.clear();
        true
    }

    fn preview(&self, conversation: &Conversation) -> String {
        conversation
            .messages
            .last()
            .map(|m| m.body.clone())
            .unwrap_or_default()
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let theme = if self.dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        if ctx.theme() != theme {
            ctx.set_theme(theme);
        }

        let mut submit = false;
        let mut enter_pressed = false;
        let mut open_settings = self.settings_open;

        ctx.input(|input| {
            for (key, index) in [
                (egui::Key::Num1, 0),
                (egui::Key::Num2, 1),
                (egui::Key::Num3, 2),
                (egui::Key::Num4, 3),
            ] {
                if input.modifiers.ctrl && input.key_pressed(key) {
                    self.select(index);
                }
            }
            if input.modifiers.ctrl && input.key_pressed(egui::Key::B) {
                self.bubbles = !self.bubbles;
            }
            if input.modifiers.ctrl && input.key_pressed(egui::Key::T) {
                self.dark = !self.dark;
            }
            if input.modifiers.ctrl && input.key_pressed(egui::Key::Comma) {
                open_settings = !open_settings;
            }
            if input.key_pressed(egui::Key::Escape) {
                open_settings = false;
            }
            if input.key_pressed(egui::Key::Enter) {
                enter_pressed = true;
            }
        });

        egui::Panel::left("conversations")
            .exact_size(260.0)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.heading("Conversations");
                ui.add_space(6.0);
                for index in 0..self.conversations.len() {
                    let name = self.conversations[index].name;
                    let preview = self.preview(&self.conversations[index]);
                    let selected = index == self.selected;
                    let response = ui.add_sized(
                        [ui.available_width(), 44.0],
                        egui::Button::selectable(selected, format!("{name}\n{preview}")),
                    );
                    if response.clicked() {
                        self.select(index);
                    }
                }
            });

        egui::Panel::bottom("composer").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 80.0).max(120.0);
                let hint = format!("Message {}", self.selected().name);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.draft)
                        .hint_text(hint)
                        .desired_width(width),
                );
                if ctx.memory(|m| m.focused()).is_none() {
                    response.request_focus();
                }
                if enter_pressed && response.has_focus() {
                    submit = true;
                }
                if ui.button("Send").clicked() {
                    submit = true;
                }
            });
            ui.add_space(6.0);
        });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading(self.selected().name);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Settings").clicked() {
                        open_settings = true;
                    }
                });
            });
            ui.separator();

            let (other, you) = if self.dark {
                (
                    egui::Color32::from_rgb(58, 58, 64),
                    egui::Color32::from_rgb(44, 76, 116),
                )
            } else {
                (
                    egui::Color32::from_rgb(214, 222, 236),
                    egui::Color32::from_rgb(196, 216, 246),
                )
            };

            egui::ScrollArea::vertical().show(ui, |ui| {
                let messages = self.selected().messages.clone();
                for message in messages {
                    let from_you = message.author == "You";
                    if self.bubbles {
                        ui.horizontal(|ui| {
                            if from_you {
                                ui.add_space(ui.available_width() * 0.35);
                            }
                            let fill = if from_you { you } else { other };
                            egui::Frame::new()
                                .fill(fill)
                                .corner_radius(8.0)
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.label(egui::RichText::new(&message.body).size(14.0));
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} {}",
                                            message.author, message.time
                                        ))
                                        .size(10.0)
                                        .weak(),
                                    );
                                });
                        });
                    } else {
                        ui.label(
                            egui::RichText::new(format!("{} {}", message.author, message.time))
                                .size(11.0)
                                .strong(),
                        );
                        ui.label(egui::RichText::new(&message.body).size(14.0));
                        ui.add_space(6.0);
                    }
                }
            });
        });

        egui::Window::new("Settings")
            .open(&mut open_settings)
            .collapsible(false)
            .resizable(false)
            .show(&ctx, |ui| {
                ui.checkbox(&mut self.bubbles, "Message bubbles");
                ui.checkbox(&mut self.dark, "Dark mode");
            });

        self.settings_open = open_settings;
        if submit {
            self.submit();
        }
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 620.0])
            .with_min_inner_size([600.0, 400.0])
            .with_always_on_top()
            .with_maximized(true)
            .with_title("Messaging (egui)"),
        ..Default::default()
    };
    eframe::run_native(
        "Messaging (egui)",
        options,
        Box::new(|_cc| Ok(Box::new(App::default()))),
    )
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn fixture_is_fixed() {
        let app = App::default();
        assert_eq!(app.conversations.len(), 4);
        assert_eq!(app.conversations[0].name, "Ada Lovelace");
        assert_eq!(app.conversations[3].messages.len(), 3);
        assert!(
            app.conversations
                .iter()
                .all(|c| (2..=6).contains(&c.messages.len()))
        );
    }

    #[test]
    fn selection_changes_the_transcript() {
        let mut app = App::default();
        app.select(2);
        assert_eq!(app.selected().name, "Alan Turing");
        assert!(app.selected().messages[0].body.contains("never halts"));
    }

    #[test]
    fn submission_appends_and_clears() {
        let mut app = App::default();
        app.draft = "  hello  ".to_string();
        let other_before = app.conversations[1].messages.len();
        assert!(app.submit());
        let last = app.selected().messages.last().unwrap().clone();
        assert_eq!(last.body, "hello");
        assert_eq!(last.author, "You");
        assert_eq!(last.time, "09:19");
        assert!(app.draft.is_empty());
        assert_eq!(app.conversations[1].messages.len(), other_before);
    }

    #[test]
    fn whitespace_is_refused() {
        let mut app = App::default();
        app.draft = "   ".to_string();
        let before = app.selected().messages.len();
        assert!(!app.submit());
        assert_eq!(app.selected().messages.len(), before);
        assert_eq!(app.draft, "   ");
    }

    #[test]
    fn toggles_keep_state() {
        let mut app = App::default();
        app.select(1);
        app.draft = "unsent".to_string();
        app.bubbles = false;
        app.dark = true;
        assert_eq!(app.selected().name, "Grace Hopper");
        assert_eq!(app.draft, "unsent");
        assert!(!app.bubbles);
    }
}
