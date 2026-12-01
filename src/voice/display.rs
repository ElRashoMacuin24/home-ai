use home_face::{Card, DisplayHandle, FaceState, LatencyRow};
use home_proactive::Reminder;
use home_telemetry::{InteractionRecord, LatencyHud, Metric, Stage, ToolCall, TurnTrace};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REFRESH: Duration = Duration::from_millis(50);

pub struct VoiceDisplay {
    handle: DisplayHandle,
    current: FaceState,
    next_refresh: Instant,
    wake: Option<Instant>,
    alert_until: Option<Instant>,
    last_activity: Vec<String>,
}

impl VoiceDisplay {
    pub fn new(handle: DisplayHandle, room: &str, sleeping: bool) -> Self {
        let current = if sleeping {
            FaceState::Sleeping
        } else {
            FaceState::Idle
        };
        handle.update(|snapshot| snapshot.room = room.to_owned());
        handle.set_state(current);
        Self {
            handle,
            current,
            next_refresh: Instant::now(),
            wake: None,
            alert_until: None,
            last_activity: Vec::new(),
        }
    }

    pub fn handle(&self) -> DisplayHandle {
        self.handle.clone()
    }

    pub fn state(&mut self, state: FaceState, at: Instant) {
        if state != self.current {
            self.current = state;
            self.handle.set_state_at(state, at);
            self.next_refresh = at;
        }
    }

    pub fn wake(&mut self, at: Instant) {
        self.wake = Some(at);
        self.handle.mark_wake(at);
        self.state(FaceState::Attentive, at);
    }

    pub fn amplitude(&self, peak: f32) {
        self.handle.set_amplitude((peak * 3.0).clamp(0.0, 1.0));
    }

    pub fn speech_started(&mut self, onset: Instant) {
        self.handle.mark_speech(onset);
        self.begin("", FaceState::Listening);
    }

    pub fn partial(&self, text: &str) {
        self.handle
            .update(|snapshot| text.clone_into(&mut snapshot.transcript));
    }

    pub fn begin(&mut self, transcript: &str, state: FaceState) {
        self.last_activity.clear();
        self.handle.update(|snapshot| {
            transcript.clone_into(&mut snapshot.transcript);
            snapshot.response.clear();
            snapshot.activity.clear();
        });
        self.state(state, Instant::now());
    }

    pub fn idle_state(&self, sleeping: bool, now: Instant) -> FaceState {
        if self.alert_until.is_some_and(|until| now < until) {
            FaceState::Alert
        } else if self
            .wake
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(450))
        {
            FaceState::Attentive
        } else if sleeping {
            FaceState::Sleeping
        } else {
            FaceState::Idle
        }
    }

    pub fn record(&mut self, record: &InteractionRecord) {
        if record
            .context
            .get("kind")
            .and_then(serde_json::Value::as_str)
            == Some("wake")
        {
            return;
        }
        if let Some(error) = &record.error {
            self.alert_until = Some(Instant::now() + Duration::from_secs(3));
            self.last_activity = vec![error.clone()];
        } else {
            self.last_activity = record
                .tool_calls
                .iter()
                .map(|tool| {
                    let state = if tool.error.is_some() {
                        "FAILED"
                    } else {
                        "COMPLETE"
                    };
                    format!("{}  {state}", tool.name.replace('_', " "))
                })
                .take(5)
                .collect();
            if let Some(speaker) = record.context["swarm_speaker"].as_str() {
                self.last_activity.insert(0, format!("SWARM / {speaker}"));
            }
        }
        if let Some(spoken) = &record.spoken_response {
            self.handle
                .update(|snapshot| spoken.clone_into(&mut snapshot.response));
        }
        self.next_refresh = Instant::now();
    }

    pub fn reminder(&self, reminder: &Reminder) {
        self.handle.update(|snapshot| {
            snapshot.card = Some(Card {
                label: "REMINDER".into(),
                value: "DUE".into(),
                detail: reminder.text.clone(),
                due_unix_ms: None,
            });
        });
    }

    pub fn refresh(
        &mut self,
        now: Instant,
        hud: &LatencyHud,
        trace: Option<&TurnTrace>,
        route: Option<&str>,
        swarm_speaker: Option<&str>,
    ) {
        if now < self.next_refresh {
            return;
        }
        self.next_refresh = now + REFRESH;
        let current = trace.map(TurnTrace::snapshot);
        let timings = current.as_ref().or_else(|| hud.latest());
        let latencies = [
            ("END OF TURN", Metric::EndOfTurn),
            ("MODEL", Metric::LlmTtft),
            ("SYNTHESIS", Metric::TtsFirstChunk),
            ("FIRST AUDIO", Metric::Ttfa),
            ("INTERRUPT", Metric::BargeInToSilence),
            ("WAKE AUDIO", Metric::WakeToAcknowledgement),
        ]
        .into_iter()
        .map(|(label, metric)| {
            let summary = hud.summary(metric);
            LatencyRow {
                label: label.into(),
                last_us: timings
                    .and_then(|timing| timing.latency_us(metric))
                    .or(summary.map(|row| row.last_us)),
                p50_us: summary.map(|row| row.p50_us),
                p95_us: summary.map(|row| row.p95_us),
            }
        })
        .collect();
        let mut activity = Vec::new();
        if let Some(route) = route {
            activity.push(
                match route {
                    "deep" => "DEEP MODEL",
                    "tools" => "LOCAL TOOLS",
                    "remember" | "recall" => "LOCAL MEMORY",
                    "swarm" => "SWARM",
                    _ => "FAST MODEL",
                }
                .to_owned(),
            );
            if let Some(speaker) = swarm_speaker {
                activity[0] = format!("SWARM / {speaker}");
            }
            if let Some(timings) = timings {
                let marked = |stage| timings.offsets_us.contains_key(&stage);
                if marked(Stage::MemoryRequested) {
                    activity.push(
                        if marked(Stage::MemoryReady) {
                            "MEMORY  READY"
                        } else {
                            "MEMORY  LOOKUP"
                        }
                        .into(),
                    );
                }
                if marked(Stage::ToolsStarted) {
                    let ready = marked(Stage::ToolsReady);
                    activity.push(
                        if ready {
                            "TOOLS  READY"
                        } else {
                            "TOOLS  RUNNING"
                        }
                        .into(),
                    );
                    if route == "deep" {
                        activity.push(
                            if ready {
                                "SPECIALISTS  READY"
                            } else {
                                "SPECIALISTS  RUNNING"
                            }
                            .into(),
                        );
                    }
                }
                if marked(Stage::LlmFirstToken) {
                    activity.push(
                        if marked(Stage::LlmFinished) {
                            "MODEL  COMPLETE"
                        } else {
                            "MODEL  STREAMING"
                        }
                        .into(),
                    );
                }
            }
        } else {
            activity.clone_from(&self.last_activity);
        }
        self.handle.update(|snapshot| {
            snapshot.activity = activity;
            snapshot.latencies = latencies;
        });
    }
}

pub fn show_tool_result(handle: &DisplayHandle, tools: &[ToolCall]) {
    // Keep the timer visible when the same reply also had read-only tools.
    let card = tools
        .iter()
        .filter_map(|tool| {
            let result = tool.result.as_ref()?;
            match tool.name.as_str() {
                "web_research" => {
                    let sources = result.get("sources")?.as_array()?;
                    Some((
                        4,
                        Card {
                            label: "WEB RESEARCH".into(),
                            value: format!("{} SOURCES", sources.len()),
                            detail: sources.first()?.get("title")?.as_str()?.to_owned(),
                            due_unix_ms: None,
                        },
                    ))
                }
                "desktop_control" => Some((
                    3,
                    Card {
                        label: "COMPUTER".into(),
                        value: result.get("action")?.as_str()?.into(),
                        detail: result.get("summary")?.as_str()?.into(),
                        due_unix_ms: None,
                    },
                )),
                "agent_task_status" | "agent_task_control" => Some((
                    4,
                    Card {
                        label: "MACHINE AGENT".into(),
                        value: result.get("status")?.as_str()?.to_uppercase(),
                        detail: result.get("summary")?.as_str()?.into(),
                        due_unix_ms: None,
                    },
                )),
                "timer" | "reminder" => {
                    let reminder: Reminder = serde_json::from_value(result.clone()).ok()?;
                    let title = tool.name.to_uppercase();
                    Some((
                        3,
                        Card {
                            label: title,
                            value: countdown(reminder.due_unix_ms),
                            detail: reminder.text,
                            due_unix_ms: Some(reminder.due_unix_ms),
                        },
                    ))
                }
                "local_time" => Some((
                    2,
                    Card {
                        label: "LOCAL TIME".into(),
                        value: result.get("time")?.as_str()?.into(),
                        detail: result.get("date")?.as_str()?.into(),
                        due_unix_ms: None,
                    },
                )),
                "calculate" => Some((
                    1,
                    Card {
                        label: "CALCULATION".into(),
                        value: result.get("value")?.as_f64()?.to_string(),
                        detail: tool.arguments.get("expression")?.as_str()?.into(),
                        due_unix_ms: None,
                    },
                )),
                _ => None,
            }
        })
        .max_by_key(|(priority, _)| *priority)
        .map(|(_, card)| card);
    if let Some(card) = card {
        handle.update(|snapshot| snapshot.card = Some(card));
    }
}

fn countdown(due_unix_ms: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let seconds = due_unix_ms.saturating_sub(now).div_ceil(1000);
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}
