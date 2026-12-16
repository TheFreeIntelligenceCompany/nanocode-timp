use nanocode::{ForkRequest, TurnResult};
use nanocode_tui::picker::{Picker, PickerItem};

use crate::app::{App, AppEvent, Overlay, PickerPurpose, Ready, TurnState, apply_tier};

#[derive(Clone)]
pub enum Before {
    Start,
    Turn(TurnResult),
}

#[derive(Clone)]
pub struct Rewind {
    pub text: String,
    pub before: Before,
}

impl App {
    pub(crate) fn open_rewind(&mut self) {
        if self.rewinds.is_empty() {
            self.flash("no prompt from this window to rewind to");
            return;
        }
        let items = self
            .rewinds
            .iter()
            .rev()
            .map(|rewind| PickerItem::choice(rewind.text.replace('\n', " ⏎ ")))
            .collect();
        let picker = Picker::new("Rewind to before", items).footer(
            "enter forks the session before that prompt and puts it in the composer · esc cancel",
        );
        let rewinds = self.rewinds.iter().rev().cloned().collect();
        self.overlay = Some(Overlay::Picker(PickerPurpose::Rewind(rewinds), picker));
    }

    pub(crate) fn rewind(&mut self, rewind: Rewind) {
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.action", action.name = "rewind", session.id = self.agent.as_ref().map(|agent| agent.session_id())).entered();
        if !matches!(self.turn, TurnState::Idle) || self.starting {
            self.flash("interrupt the running turn (esc) before rewinding");
            return;
        }
        let Some(previous) = self.agent.clone() else {
            return;
        };
        self.composer.set_text(rewind.text);
        let host = self.host.clone();
        let model = self.model.clone();
        let route = self.route;
        let thinking = self.thinking;
        let tier = self.tier;
        let tx = self.tx.clone();
        self.starting = true;
        nanocode_platform::spawn_task(async move {
            let ready = async {
                let (agent, events, history) = match rewind.before {
                    Before::Start => {
                        let (agent, events) = host.start(&model, thinking, route).await?;
                        apply_tier(&agent, &model, tier).await?;
                        (agent, events, None)
                    }
                    Before::Turn(result) => {
                        let (agent, events) = previous.fork(ForkRequest::at_turn(&result)).await?;
                        let history = match host.config.store.as_ref() {
                            Some(store) => {
                                agent.flush().await?;
                                Some(store.load(&agent.session_id()).await?.into_transcript()?)
                            }
                            None => None,
                        };
                        (agent, events, history)
                    }
                };
                Ok::<_, crate::host::Error>(Ready {
                    notice: format!(
                        "rewound into session {} · the earlier one stays under /resume",
                        agent.session_id()
                    ),
                    agent,
                    events,
                    model,
                    route,
                    thinking,
                    tier,
                    history,
                    reset_transcript: true,
                    pending: Vec::new(),
                    prompts: Vec::new(),
                })
            };
            let event = match ready.await {
                Ok(ready) => {
                    drop(previous.flush().await);
                    drop(previous.shutdown().await);
                    AppEvent::AgentReady(Box::new(ready))
                }
                Err(error) => AppEvent::AgentFailed(format!("rewind failed: {error}")),
            };
            drop(tx.send(event));
        });
    }
}
