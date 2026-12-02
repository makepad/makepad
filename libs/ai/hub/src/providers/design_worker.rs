//! Unified provider-agnostic facade over persistent warm design-iteration
//! workers ([`crate::providers::codex_app::CodexAppWorker`] for Astra Fast/Med
//! and [`crate::providers::agy_acp::AcpWorker`] for Neon Low/Med/High).
//!
//! Callers in Makepad Town talk only to [`DesignEngine`], [`DesignPrompt`],
//! [`DesignEvent`], and [`DesignWorker`]:
//! - Switching tiers within the same backend (`AstraFast <-> AstraMed` or
//!   `NeonLow <-> NeonMed <-> NeonHigh`) reuses the already-warm child process
//!   with zero respawn (`0 ms` / `0.7 ms`).
//! - Switching across backends (`Astra <-> Neon`) starts the target backend
//!   first so a missing CLI leaves the previous warm session intact, then
//!   cleanly drops and reaps the replaced backend.

use crate::providers::agy_acp::{AcpEvent, AcpPrompt, AcpWorker, NeonTier};
use crate::providers::agy_cli::find_agy;
use crate::providers::codex_app::{
    CodexAppWorker, CodexEffort, CodexEvent, CodexPrompt, ASTRA_MODEL,
};
use crate::providers::codex_cli::find_codex;

/// Selectable interactive UI design engines across Codex Astra and Agy Neon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesignEngine {
    AstraFast,
    AstraMed,
    NeonLow,
    NeonMed,
    NeonHigh,
}

impl DesignEngine {
    pub const ALL: [DesignEngine; 5] = [
        DesignEngine::AstraFast,
        DesignEngine::AstraMed,
        DesignEngine::NeonLow,
        DesignEngine::NeonMed,
        DesignEngine::NeonHigh,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::AstraFast => "astra-fast",
            Self::AstraMed => "astra-med",
            Self::NeonLow => "neon-low",
            Self::NeonMed => "neon-med",
            Self::NeonHigh => "neon-high",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim() {
            "astra-fast" => Some(Self::AstraFast),
            "astra-med" => Some(Self::AstraMed),
            "neon-low" => Some(Self::NeonLow),
            "neon-med" => Some(Self::NeonMed),
            "neon-high" => Some(Self::NeonHigh),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::AstraFast => "Astra Fast",
            Self::AstraMed => "Astra Med",
            Self::NeonLow => "Neon Low",
            Self::NeonMed => "Neon Med",
            Self::NeonHigh => "Neon High",
        }
    }

    pub fn model_id(self) -> &'static str {
        match self {
            Self::AstraFast | Self::AstraMed => ASTRA_MODEL,
            Self::NeonLow => NeonTier::Low.model_id(),
            Self::NeonMed => NeonTier::Medium.model_id(),
            Self::NeonHigh => NeonTier::High.model_id(),
        }
    }

    pub fn is_codex(self) -> bool {
        matches!(self, Self::AstraFast | Self::AstraMed)
    }

    pub fn is_neon(self) -> bool {
        !self.is_codex()
    }

    pub fn neon_tier(self) -> Option<NeonTier> {
        match self {
            Self::NeonLow => Some(NeonTier::Low),
            Self::NeonMed => Some(NeonTier::Medium),
            Self::NeonHigh => Some(NeonTier::High),
            Self::AstraFast | Self::AstraMed => None,
        }
    }

    pub fn codex_effort(self) -> Option<CodexEffort> {
        match self {
            Self::AstraFast => Some(CodexEffort::Low),
            Self::AstraMed => Some(CodexEffort::Medium),
            Self::NeonLow | Self::NeonMed | Self::NeonHigh => None,
        }
    }

    /// Cheap local probe: whether this engine's backing CLI is available and
    /// `MAKEPAD_AI_PROVIDER` is not `none`.
    pub fn available(self) -> bool {
        if super::no_model().is_some() {
            return false;
        }
        if self.is_codex() {
            find_codex().is_some()
        } else {
            find_agy().is_some()
        }
    }

    fn from_neon_tier(tier: NeonTier) -> Self {
        match tier {
            NeonTier::Low => Self::NeonLow,
            NeonTier::Medium => Self::NeonMed,
            NeonTier::High => Self::NeonHigh,
        }
    }

    fn from_codex_effort(effort: CodexEffort) -> Self {
        match effort {
            CodexEffort::Low => Self::AstraFast,
            CodexEffort::Medium | CodexEffort::High => Self::AstraMed,
        }
    }
}

/// Prompt payload shared across both design backends.
#[derive(Clone, Debug)]
pub struct DesignPrompt {
    pub text: String,
    /// Optional PNG bytes sent inline via ACP (`agy`) or staged privately via
    /// `localImage` (`codex`).
    pub image_png: Option<Vec<u8>>,
}

/// Unified asynchronous event stream emitted by [`DesignWorker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesignEvent {
    Ready {
        engine: DesignEngine,
        session_id: String,
        supports_image: bool,
    },
    EngineChanged {
        engine: DesignEngine,
    },
    ThoughtDelta(String),
    TextDelta(String),
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
    },
    TurnDone {
        text: String,
        thought: String,
    },
    Cancelled,
    Error(String),
}

enum Backend {
    Agy(AcpWorker),
    Codex(CodexAppWorker),
}

/// Provider-agnostic persistent warm worker for live UI design iteration.
pub struct DesignWorker {
    engine: DesignEngine,
    backend: Backend,
}

impl DesignWorker {
    /// Start a persistent warm worker for `engine`.
    pub fn start(engine: DesignEngine) -> Result<Self, String> {
        let backend = Self::spawn_backend(engine)?;
        Ok(Self { engine, backend })
    }

    /// Wrap an existing [`AcpWorker`] (useful for deterministic unit tests).
    pub fn from_agy(engine: DesignEngine, worker: AcpWorker) -> Self {
        Self {
            engine,
            backend: Backend::Agy(worker),
        }
    }

    /// Wrap an existing [`CodexAppWorker`] (useful for deterministic unit tests).
    pub fn from_codex(engine: DesignEngine, worker: CodexAppWorker) -> Self {
        Self {
            engine,
            backend: Backend::Codex(worker),
        }
    }

    /// Currently active engine.
    pub fn engine(&self) -> DesignEngine {
        self.engine
    }

    /// Switch engines cleanly:
    /// - within `AstraFast <-> AstraMed` or `NeonLow <-> NeonMed <-> NeonHigh`:
    ///   reuses the warm process with zero respawn;
    /// - across `Astra <-> Neon`: starts the new backend first (preserving the
    ///   existing warm worker on error), then swaps and drops the old backend.
    pub fn set_engine(&mut self, engine: DesignEngine) -> Result<(), String> {
        self.set_engine_with(engine, Self::spawn_backend)
    }

    fn set_engine_with(
        &mut self,
        engine: DesignEngine,
        spawn: impl FnOnce(DesignEngine) -> Result<Backend, String>,
    ) -> Result<(), String> {
        if engine == self.engine {
            return Ok(());
        }
        match (&self.backend, engine.neon_tier(), engine.codex_effort()) {
            (Backend::Agy(agy), Some(tier), None) => {
                agy.set_model(tier);
                self.engine = engine;
                Ok(())
            }
            (Backend::Codex(codex), None, Some(effort)) => {
                codex.set_effort(effort);
                self.engine = engine;
                Ok(())
            }
            _ => {
                let next = spawn(engine)?;
                self.backend = next;
                self.engine = engine;
                Ok(())
            }
        }
    }

    /// Open a clean session on the same already-warm backend process.
    pub fn reset_session(&self) {
        match &self.backend {
            Backend::Agy(agy) => {
                agy.reset_session(self.engine.neon_tier().unwrap_or(NeonTier::Low));
            }
            Backend::Codex(codex) => codex.reset_session(),
        }
    }

    /// Submit one design iteration turn.
    pub fn send_prompt(&self, turn: u64, prompt: DesignPrompt) {
        match &self.backend {
            Backend::Agy(agy) => agy.send_prompt(
                turn,
                AcpPrompt {
                    text: prompt.text,
                    image_png: prompt.image_png,
                },
            ),
            Backend::Codex(codex) => codex.send_prompt(
                turn,
                CodexPrompt {
                    text: prompt.text,
                    image_png: prompt.image_png,
                },
            ),
        }
    }

    /// Immediately cancel any in-flight turn.
    pub fn cancel(&self) {
        match &self.backend {
            Backend::Agy(agy) => agy.cancel(),
            Backend::Codex(codex) => codex.cancel(),
        }
    }

    /// Non-blocking poll for the next [`DesignEvent`].
    pub fn try_recv(&self) -> Option<(u64, DesignEvent)> {
        match &self.backend {
            Backend::Agy(agy) => agy.try_recv().map(|(turn, ev)| (turn, map_acp_event(self.engine, ev))),
            Backend::Codex(codex) => {
                codex.try_recv().map(|(turn, ev)| (turn, map_codex_event(self.engine, ev)))
            }
        }
    }

    fn spawn_backend(engine: DesignEngine) -> Result<Backend, String> {
        if let Some(tier) = engine.neon_tier() {
            Ok(Backend::Agy(AcpWorker::start(tier)?))
        } else {
            let effort = engine.codex_effort().unwrap_or(CodexEffort::Low);
            Ok(Backend::Codex(CodexAppWorker::start(effort)?))
        }
    }
}

fn map_acp_event(current: DesignEngine, ev: AcpEvent) -> DesignEvent {
    match ev {
        AcpEvent::Ready {
            session_id,
            supports_image,
        } => DesignEvent::Ready {
            engine: current,
            session_id,
            supports_image,
        },
        AcpEvent::ModelChanged { model_id } => DesignEvent::EngineChanged {
            engine: NeonTier::from_model_id(&model_id)
                .map(DesignEngine::from_neon_tier)
                .unwrap_or(current),
        },
        AcpEvent::ThoughtDelta(s) => DesignEvent::ThoughtDelta(s),
        AcpEvent::TextDelta(s) => DesignEvent::TextDelta(s),
        AcpEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
        } => DesignEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
        },
        AcpEvent::TurnDone { text, thought } => DesignEvent::TurnDone { text, thought },
        AcpEvent::Cancelled => DesignEvent::Cancelled,
        AcpEvent::Error(e) => DesignEvent::Error(e),
    }
}

fn map_codex_event(current: DesignEngine, ev: CodexEvent) -> DesignEvent {
    match ev {
        CodexEvent::Ready { thread_id } => DesignEvent::Ready {
            engine: current,
            session_id: thread_id,
            supports_image: true,
        },
        CodexEvent::EffortChanged { effort } => DesignEvent::EngineChanged {
            engine: DesignEngine::from_codex_effort(effort),
        },
        CodexEvent::ThoughtDelta(s) => DesignEvent::ThoughtDelta(s),
        CodexEvent::TextDelta(s) => DesignEvent::TextDelta(s),
        CodexEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
        } => DesignEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
        },
        CodexEvent::TurnDone { text, thought } => DesignEvent::TurnDone { text, thought },
        CodexEvent::Cancelled => DesignEvent::Cancelled,
        CodexEvent::Error(e) => DesignEvent::Error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_engine_metadata_and_event_mapping_roundtrip() {
        for engine in DesignEngine::ALL {
            assert_eq!(DesignEngine::from_id(engine.id()), Some(engine));
            assert!(!engine.label().is_empty());
            assert!(!engine.model_id().is_empty());
            assert_ne!(engine.is_codex(), engine.is_neon());
            assert_eq!(engine.codex_effort().is_some(), engine.is_codex());
            assert_eq!(engine.neon_tier().is_some(), engine.is_neon());
        }
        assert_eq!(DesignEngine::from_id("unknown"), None);

        assert_eq!(
            map_acp_event(
                DesignEngine::NeonLow,
                AcpEvent::ModelChanged {
                    model_id: "gemini-4-neon-high".to_string(),
                }
            ),
            DesignEvent::EngineChanged {
                engine: DesignEngine::NeonHigh,
            }
        );
        assert_eq!(
            map_codex_event(
                DesignEngine::AstraFast,
                CodexEvent::EffortChanged {
                    effort: CodexEffort::Medium,
                }
            ),
            DesignEvent::EngineChanged {
                engine: DesignEngine::AstraMed,
            }
        );
        assert_eq!(
            map_codex_event(
                DesignEngine::AstraFast,
                CodexEvent::Ready {
                    thread_id: "thr-1".to_string(),
                }
            ),
            DesignEvent::Ready {
                engine: DesignEngine::AstraFast,
                session_id: "thr-1".to_string(),
                supports_image: true,
            }
        );
    }

    #[cfg(unix)]
    fn recv_until(
        worker: &DesignWorker,
        timeout: std::time::Duration,
        mut pred: impl FnMut(u64, &DesignEvent) -> bool,
    ) -> Vec<(u64, DesignEvent)> {
        let deadline = std::time::Instant::now() + timeout;
        let mut collected = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Some((turn, ev)) = worker.try_recv() {
                let done = pred(turn, &ev);
                collected.push((turn, ev));
                if done {
                    return collected;
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        panic!("timed out waiting for DesignEvent; collected so far: {collected:?}");
    }

    #[cfg(unix)]
    #[test]
    fn design_worker_switches_same_family_in_place_and_cross_family_cleanly() {
        use crate::providers::cli::turn_dir;
        use std::path::PathBuf;

        let dir = turn_dir("design-worker-test");
        let codex_script = dir.join("mock_codex.sh");
        std::fs::write(
            &codex_script,
            r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$req_id"
            ;;
        *'"method":"thread/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"codex-%s"}}}\n' "$req_id" "$$"
            ;;
        *'"method":"turn/start"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            erest=${line#*\"effort\":\"}
            effort=${erest%%\"*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"ct-1","status":"inProgress","items":[]}}}\n' "$req_id"
            printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"codex-%s","turnId":"ct-1","itemId":"m1","delta":"codex:%s:%s"}}\n' "$$" "$$" "$effort"
            printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"codex-%s","turn":{"id":"ct-1","status":"completed","items":[]}}}\n' "$$"
            ;;
    esac
done
"#,
        )
        .unwrap();

        let agy_script = dir.join("mock_agy.sh");
        std::fs::write(
            &agy_script,
            r#"#!/bin/sh
model=""
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{"agentCapabilities":{"promptCapabilities":{"image":true}}}}\n' "$req_id"
            ;;
        *'"method":"session/new"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-%s"}}\n' "$req_id" "$$"
            ;;
        *'"method":"session/set_model"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            mrest=${line#*\"modelId\":\"}
            model=${mrest%%\"*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$req_id"
            ;;
        *'"method":"session/prompt"'*)
            rest=${line#*\"id\":}; req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy:%s:%s"}}}}\n' "$$" "$$" "$model"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
            ;;
    esac
done
"#,
        )
        .unwrap();

        let timeout = std::time::Duration::from_secs(5);
        let codex = CodexAppWorker::start_with_command(
            PathBuf::from("/bin/sh"),
            vec![codex_script.to_string_lossy().into_owned()],
            dir.clone(),
            CodexEffort::Low,
        )
        .unwrap();
        let mut worker = DesignWorker::from_codex(DesignEngine::AstraFast, codex);

        let ready = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, DesignEvent::Ready { .. })
        });
        let codex_sid = match ready.last() {
            Some((0, DesignEvent::Ready { engine, session_id, supports_image })) => {
                assert_eq!(*engine, DesignEngine::AstraFast);
                assert!(*supports_image);
                session_id.clone()
            }
            other => panic!("expected Ready, got {other:?}"),
        };

        // 1. Same-family AstraFast -> AstraMed reuses the same warm Codex process (no spawn).
        worker
            .set_engine_with(DesignEngine::AstraMed, |_| {
                panic!("same-family switch must not respawn")
            })
            .unwrap();
        assert_eq!(worker.engine(), DesignEngine::AstraMed);
        let changed = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, DesignEvent::EngineChanged { .. })
        });
        assert_eq!(
            changed,
            vec![(
                0,
                DesignEvent::EngineChanged {
                    engine: DesignEngine::AstraMed,
                },
            )]
        );
        worker.send_prompt(
            1,
            DesignPrompt {
                text: "check".to_string(),
                image_png: None,
            },
        );
        let t1 = recv_until(&worker, timeout, |turn, ev| {
            turn == 1 && matches!(ev, DesignEvent::TurnDone { .. })
        });
        let expected_pid = codex_sid.strip_prefix("codex-").unwrap();
        assert!(matches!(
            t1.last(),
            Some((1, DesignEvent::TurnDone { text, .. })) if text == &format!("codex:{expected_pid}:medium")
        ));

        // 2. Failed cross-family switch keeps the existing warm Codex worker intact.
        let err = worker
            .set_engine_with(DesignEngine::NeonHigh, |_| Err("agy missing".to_string()))
            .unwrap_err();
        assert_eq!(err, "agy missing");
        assert_eq!(worker.engine(), DesignEngine::AstraMed);

        // 3. Successful cross-family AstraMed -> NeonLow swaps to Agy and works cleanly,
        // then same-family NeonLow -> NeonHigh reuses the warm Agy process.
        let agy_script_clone = agy_script.clone();
        let dir_clone = dir.clone();
        worker
            .set_engine_with(DesignEngine::NeonLow, move |engine| {
                let tier = engine.neon_tier().unwrap();
                Ok(Backend::Agy(AcpWorker::start_with_command(
                    PathBuf::from("/bin/sh"),
                    vec![agy_script_clone.to_string_lossy().into_owned()],
                    dir_clone,
                    tier,
                )?))
            })
            .unwrap();
        assert_eq!(worker.engine(), DesignEngine::NeonLow);
        let agy_ready = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, DesignEvent::Ready { .. })
        });
        let agy_sid = match agy_ready.last() {
            Some((0, DesignEvent::Ready { engine, session_id, supports_image })) => {
                assert_eq!(*engine, DesignEngine::NeonLow);
                assert!(*supports_image);
                session_id.clone()
            }
            other => panic!("expected Agy Ready, got {other:?}"),
        };

        worker
            .set_engine_with(DesignEngine::NeonHigh, |_| {
                panic!("same-family Neon switch must not respawn")
            })
            .unwrap();
        let neon_changed = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, DesignEvent::EngineChanged { .. })
        });
        assert_eq!(
            neon_changed,
            vec![(
                0,
                DesignEvent::EngineChanged {
                    engine: DesignEngine::NeonHigh,
                },
            )]
        );
        worker.send_prompt(
            2,
            DesignPrompt {
                text: "refine".to_string(),
                image_png: None,
            },
        );
        let t2 = recv_until(&worker, timeout, |turn, ev| {
            turn == 2 && matches!(ev, DesignEvent::TurnDone { .. })
        });
        let agy_pid = agy_sid.strip_prefix("agy-").unwrap();
        assert!(matches!(
            t2.last(),
            Some((2, DesignEvent::TurnDone { text, .. })) if text == &format!("agy:{agy_pid}:gemini-4-neon-high")
        ));

        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
