//! Games page, server running: each match now, with its own balance changes
//! (`game-balance PORT {JSON}`: combat, arena and the social lobby), an
//! arena match's RULES screen (`game-rule PORT RULE VALUE`) and where god
//! voice goes (`god-target`). Only that match changes, at once; the Balance
//! tab changes every server. Shared by the launcher and the VM app, which
//! send the lines their own way (stdin, the VM's command pipe).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use serde_json::{Map, Value};

use super::{c_accent, c_green, c_muted, card, hint, pill, settings};

/// An arena match's rules as its RULES screen names them (the server's
/// `rules::API_NAMES`), with their range; `None`: on/off.
const MATCH_RULES: [(&str, Option<(i32, i32)>); 22] = [
    ("MINUTES", Some((0, 60))),
    ("SECONDS", Some((0, 59))),
    ("BLUE SCORE", Some((0, 99))),
    ("ORANGE SCORE", Some((0, 99))),
    ("DISC LOCATION", Some((0, 2))),
    ("GOAL STOPS TIME", None),
    ("RESPAWN TIME", Some((0, 99))),
    ("CATAPULT TIME", Some((0, 99))),
    ("ROUND COUNT", Some((1, 99))),
    ("ROUNDS PLAYED", Some((0, 1))),
    ("ROUND WAIT TIME", Some((0, 59))),
    ("CARRY POINTS OVER", None),
    ("BLUE ROUNDS WON", Some((0, 99))),
    ("ORANGE ROUNDS WON", Some((0, 99))),
    ("OVERTIME", Some((0, 2))),
    ("STANDARD CHASSIS", None),
    ("MERCY ENABLED", None),
    ("MERCY SCORE DIFF", Some((0, 99))),
    ("TEAM ONLY VOICE", None),
    ("DISC CURVE", None),
    ("SELF-GOALING", None),
    ("GOALIE PING ADV", None),
];

/// One match's editor, by its UDP port.
#[derive(Default)]
struct Edit {
    rule: usize,
    value: i32,
    /// The balance editor is open, on these changes (from the match's own
    /// when opened).
    balance: Option<(settings::State, Map<String, Value>)>,
}

#[derive(Default)]
pub struct Edits {
    per: HashMap<u64, Edit>,
    /// What was last sent, shown for a while.
    notice: Option<(Instant, String)>,
}

/// The card. Returns the lines to send, each with what it does.
pub fn running(ui: &mut egui::Ui, servers: &[Value], ed: &mut Edits) -> Vec<(String, String)> {
    let busy: Vec<&Value> = servers.iter().filter(|s| s["session"].is_object()).collect();
    let mut lines: Vec<(String, String)> = Vec::new();
    card(ui, "Running matches", |ui| {
        hint(ui, "Change one match while it is played: its balance (any mode), an arena match's RULES screen, and whether it hears god voice. Only that match changes, at once. The Balance tab changes every server.");
        if let Some((at, text)) = &ed.notice {
            if at.elapsed() < Duration::from_secs(8) {
                ui.label(RichText::new(format!("✔ {text}")).color(c_green()));
            }
        }
        if busy.is_empty() {
            return hint(ui, "No matches right now.");
        }
        // Servers before 0.7.4 list none of this, and ignore the lines.
        if busy.iter().any(|s| s.get("god_voice").is_none()) {
            hint(ui, "The running server is older than 0.7.4: it can't change one match or aim god voice. Update it and restart it to use these.");
            return;
        }
        let hearing: Vec<u64> = busy.iter().filter(|s| s["god_voice"].as_bool() == Some(true)).filter_map(|s| s["port"].as_u64()).collect();
        let all_hear = hearing.len() == busy.len();
        ui.horizontal(|ui| {
            ui.label(RichText::new("God voice goes to").strong());
            let to = if all_hear {
                "every match".to_string()
            } else if hearing.is_empty() {
                "no running match".to_string()
            } else {
                hearing.iter().map(|p| format!("UDP {p}")).collect::<Vec<_>>().join(", ")
            };
            ui.label(RichText::new(to).color(c_accent()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!all_hear, egui::Button::new("Speak to all")).clicked() {
                    lines.push(("God voice now goes to every match".into(), "god-target all".into()));
                }
            });
        });
        for s in busy {
            let port = s["port"].as_u64().unwrap_or(0);
            let x = &s["session"];
            let mode = x["mode"].as_str().unwrap_or("?");
            ui.add_space(8.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("UDP {port}")).strong());
                ui.label(RichText::new(format!("{mode} · {}", x["map"].as_str().unwrap_or(""))).color(c_muted()));
                if let (Some(b), Some(o)) = (x["score"]["blue"].as_u64(), x["score"]["orange"].as_u64()) {
                    ui.label(RichText::new(format!("Blue {b} – {o} Orange")).color(c_accent()));
                }
            });
            // God voice.
            ui.horizontal(|ui| {
                let hears = s["god_voice"].as_bool() == Some(true);
                if hears {
                    pill(ui, "🎙 hears god voice", c_green());
                } else {
                    ui.label(RichText::new("🔇 doesn't hear god voice").color(c_muted()));
                }
                let only = hears && hearing.len() == 1;
                if ui.add_enabled(!only, egui::Button::new("🎙 Speak only here")).on_hover_text("God voice goes to this match alone; the others carry on undisturbed").clicked() {
                    lines.push((format!("God voice now goes to UDP {port} only"), format!("god-target {port}")));
                }
            });
            let e = ed.per.entry(port).or_default();
            // An arena match's RULES screen.
            if let Some(rules) = x["rules"].as_object() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Rule").strong());
                    let before = e.rule;
                    egui::ComboBox::from_id_salt(("match-rule", port)).selected_text(MATCH_RULES[e.rule].0).width(200.0).show_ui(ui, |ui| {
                        for (i, (n, _)) in MATCH_RULES.iter().enumerate() {
                            let now = rules.get(*n).and_then(Value::as_i64).map_or(String::new(), |v| format!("  ({v})"));
                            ui.selectable_value(&mut e.rule, i, format!("{n}{now}"));
                        }
                    });
                    let (name, range) = MATCH_RULES[e.rule];
                    let current = rules.get(name).and_then(Value::as_i64).unwrap_or(0) as i32;
                    if e.rule != before {
                        e.value = current;
                    }
                    match range {
                        Some((lo, hi)) => {
                            ui.add(egui::DragValue::new(&mut e.value).range(lo..=hi));
                        }
                        None => {
                            let mut on = e.value != 0;
                            ui.checkbox(&mut on, "on");
                            e.value = i32::from(on);
                        }
                    }
                    ui.label(RichText::new(format!("now {current}")).color(c_muted()));
                    if ui.add_enabled(e.value != current, egui::Button::new("Apply to this match")).clicked() {
                        lines.push((format!("{name} set to {} on UDP {port}", e.value), format!("game-rule {port} {name} {}", e.value)));
                    }
                });
            }
            // Its own balance.
            let own = x["balance"].as_object().cloned().unwrap_or_default();
            let n = settings::changed_count(&own);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Balance").strong());
                ui.label(RichText::new(if n == 0 { "the server's".to_string() } else { format!("the server's, with {n} changed for this match") }).color(c_muted()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if e.balance.is_some() {
                        if ui.button("Close").clicked() {
                            e.balance = None;
                        }
                    } else if ui.button("Edit for this match").clicked() {
                        let mut st = settings::State::default();
                        st.game = if mode.to_lowercase().contains("combat") { settings::Game::Combat } else { settings::Game::Arena };
                        e.balance = Some((st, own.clone()));
                    }
                });
            });
            if let Some((st, changes)) = e.balance.as_mut() {
                settings::editor(ui, st, changes, &format!("Balance for UDP {port}"), "This match's own changes, on top of the Balance tab's. Its players get them as soon as you apply.");
                ui.horizontal(|ui| {
                    if ui.add_enabled(*changes != own, egui::Button::new("Apply to this match")).clicked() {
                        let json = serde_json::to_string(changes).unwrap_or_else(|_| "{}".into());
                        lines.push((format!("Balance sent to UDP {port}"), format!("game-balance {port} {json}")));
                    }
                    if ui.add_enabled(n > 0, egui::Button::new("Back to the server's")).clicked() {
                        changes.clear();
                        lines.push((format!("UDP {port} back to the server's balance"), format!("game-balance {port} {{}}")));
                    }
                });
            }
        }
    });
    if let Some((what, _)) = lines.last() {
        ed.notice = Some((Instant::now(), format!("{what} (the list catches up in a few seconds)")));
    }
    lines
}
