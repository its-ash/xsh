//! Agent mode: plan, run approved commands, observe, repeat, up to a step limit.

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::assistant::{Assistant, run_command_tool};
use crate::context::{Context, redact_secrets, strip_ansi};
use crate::provider::{
    AiProvider, AiRequest, AiResponse, ChatMessage, Role, StopReason, StreamEvent, TokenUsage,
    ToolSpec, tail,
};
use crate::safety::Verdict;
use crate::{Error, Result, prompts};

/// Cap on tool calls per goal when the user approves each step.
pub const MAX_STEPS: usize = 10;
/// Cap on tool calls per goal in autopilot, where no one approves each step.
pub const AUTOPILOT_MAX_STEPS: usize = 50;
const OUTPUT_LIMIT: usize = 6_000;

/// The user's answer for one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// Run it.
    Run,
    /// Do not run it; tell the model.
    Skip,
    /// Stop the agent.
    Abort,
}

/// Result of running one command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit status.
    pub status: i32,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

/// What happened at a step, reported to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepEvent<'a> {
    /// The agent waits for the model.
    Thinking,
    /// Incremental text chunk streamed from the model.
    TextDelta(String),
    /// The provider is retrying after a transient failure.
    Retry {
        /// 1-based retry attempt number.
        attempt: u32,
        /// Delay before the retry in milliseconds.
        wait_ms: u64,
    },
    /// Running the second-opinion LLM safety review for a command.
    CheckingSafety(String),
    /// The model wrote text together with a command.
    Said {
        /// What the model wrote.
        text: &'a str,
    },
    /// The guard refused the command.
    Blocked {
        /// Step number, from 1.
        step: usize,
        /// Command.
        command: &'a str,
        /// Verdict text.
        reason: String,
    },
    /// The command ran.
    Ran {
        /// Step number, from 1.
        step: usize,
        /// Command.
        command: &'a str,
        /// Output.
        output: &'a CommandOutput,
    },
}

/// The UI side of the agent loop.
#[async_trait]
pub trait AgentHost: Send {
    /// Asks whether to run `command` at `step`.
    async fn approve(&mut self, step: usize, command: &str, reason: &str) -> Approval;
    /// Runs an approved command.
    async fn run(&mut self, command: &str) -> CommandOutput;
    /// Reports progress.
    fn event(&mut self, event: StepEvent<'_>);
    /// Whether the user stopped the agent during the last command.
    fn stopped(&self) -> bool {
        false
    }
    /// Extra tools beyond `run_command` (for example, workspace file tools).
    fn extra_tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }
    /// Executes a non-`run_command` tool call, returning `None` if unknown.
    async fn run_tool(
        &mut self,
        _step: usize,
        _name: &str,
        _args: &serde_json::Value,
    ) -> Option<String> {
        None
    }
    /// Optional dynamic shell state (current directory, git branch) refreshed
    /// before each subsequent turn so the model does not see stale state.
    fn refresh_context(&self) -> Option<String> {
        None
    }
}

/// Why the agent stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The model gave a final answer.
    Done,
    /// The user aborted.
    Aborted,
    /// The step limit was reached.
    StepLimit,
}

/// Agent result.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// Why it stopped.
    pub stop: Stop,
    /// The model's final text.
    pub summary: String,
    /// Full conversation, for the transcript.
    pub messages: Vec<ChatMessage>,
    /// Tool calls made.
    pub steps: usize,
    /// Total token usage accumulated across all provider calls.
    pub usage: TokenUsage,
}

/// Failure during an agent run, preserving executed steps, partial messages,
/// and accumulated token usage so callers can recover and save partial
/// transcripts.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct AgentError {
    /// Underlying provider or I/O error.
    #[source]
    pub source: Error,
    /// Messages recorded before the failure.
    pub messages: Vec<ChatMessage>,
    /// Number of tool steps attempted before the failure.
    pub steps: usize,
    /// Token usage accumulated before the failure.
    pub usage: TokenUsage,
}

const TRUNCATED_OUTPUT: &str = "[older tool output truncated to fit context window]";

fn render(out: &CommandOutput) -> String {
    let stdout = redact_secrets(&strip_ansi(&out.stdout));
    let stderr = redact_secrets(&strip_ansi(&out.stderr));
    format!(
        "exit status: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        tail(&stdout, OUTPUT_LIMIT),
        tail(&stderr, OUTPUT_LIMIT / 2)
    )
}

fn message_bytes(m: &ChatMessage) -> usize {
    let calls: usize = m
        .tool_calls
        .iter()
        .map(|c| c.id.len() + c.name.len() + c.arguments.to_string().len())
        .sum();
    m.content.len() + calls + m.tool_call_id.as_ref().map_or(0, String::len)
}

fn prune_messages(messages: &mut Vec<ChatMessage>, max_context_tokens: u32) {
    let budget = usize::try_from(max_context_tokens)
        .unwrap_or(usize::MAX)
        .saturating_mul(4);
    let mut total: usize = messages.iter().map(message_bytes).sum();
    if total <= budget {
        return;
    }
    let last_tool = messages.iter().rposition(|m| m.role == Role::Tool);
    for (idx, m) in messages.iter_mut().enumerate() {
        if total <= budget {
            break;
        }
        if m.role == Role::Tool
            && Some(idx) != last_tool
            && m.content.len() > TRUNCATED_OUTPUT.len()
        {
            let old = m.content.len();
            TRUNCATED_OUTPUT.clone_into(&mut m.content);
            total = total.saturating_sub(old).saturating_add(m.content.len());
        }
    }
    if total <= budget {
        return;
    }
    let mut turns = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.role == Role::Assistant).then_some(i));
    if let Some(first) = turns.next() {
        let mut end = first;
        for next in turns {
            total = total.saturating_sub(messages[end..next].iter().map(message_bytes).sum());
            end = next;
            if total <= budget {
                break;
            }
        }
        messages.drain(first..end);
    }
    if total > budget
        && let Some(m) = messages.last_mut().filter(|m| m.role == Role::Tool)
    {
        let status = m
            .content
            .lines()
            .next()
            .filter(|line| line.starts_with("exit status: "))
            .unwrap_or_default();
        let prefix = format!("{status}\n[truncated]\n");
        let keep = m
            .content
            .len()
            .saturating_sub(total - budget)
            .saturating_sub(prefix.len());
        m.content = format!("{prefix}{}", tail(&m.content, keep));
    }
}

fn emit_stream_event(host: &mut dyn AgentHost, ev: StreamEvent) {
    match ev {
        StreamEvent::TextDelta(chunk) => host.event(StepEvent::TextDelta(chunk)),
        StreamEvent::Retry { attempt, wait_ms } => {
            host.event(StepEvent::Retry { attempt, wait_ms });
        }
    }
}

async fn complete_streaming_turn(
    provider: &dyn AiProvider,
    mut req: AiRequest,
    host: &mut dyn AgentHost,
) -> Result<AiResponse> {
    let mut attempt = 0;
    loop {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let fut = provider.complete_events(req.clone(), Some(tx));
        tokio::pin!(fut);
        let res = loop {
            tokio::select! {
                biased;
                maybe_ev = rx.recv() => {
                    if let Some(ev) = maybe_ev {
                        emit_stream_event(host, ev);
                    } else {
                        break fut.await;
                    }
                }
                res = &mut fut => {
                    break res;
                }
            }
        };
        while let Ok(ev) = rx.try_recv() {
            emit_stream_event(host, ev);
        }
        let resp = res?;
        if resp.stop == StopReason::Length && attempt == 0 {
            attempt += 1;
            req.max_tokens = req.max_tokens.saturating_mul(2).clamp(4_096, 16_384);
            continue;
        }
        return resp.require_complete();
    }
}

/// Runs the agent loop for `goal`, up to [`MAX_STEPS`] tool calls.
///
/// # Errors
///
/// Fails if the provider fails.
pub async fn run(
    assistant: &Assistant<'_>,
    goal: &str,
    ctx: &Context,
    host: &mut dyn AgentHost,
) -> Result<Outcome> {
    run_limited(assistant, goal, ctx, host, MAX_STEPS).await
}

/// Runs the agent loop for `goal`, up to `max_steps` tool calls.
///
/// Every command passes [`Assistant::check`] (rule guard plus LLM review) and
/// then `host.approve` before it runs.
///
/// # Errors
///
/// Fails if the provider fails.
pub async fn run_limited(
    assistant: &Assistant<'_>,
    goal: &str,
    ctx: &Context,
    host: &mut dyn AgentHost,
    max_steps: usize,
) -> Result<Outcome> {
    run_limited_with_partial(assistant, goal, ctx, host, max_steps)
        .await
        .map_err(|e| e.source)
}

enum CallOutcome {
    Reply(String),
    Abort,
}

async fn execute_tool_call(
    assistant: &Assistant<'_>,
    ctx: &Context,
    host: &mut dyn AgentHost,
    step: usize,
    call: &crate::provider::ToolCall,
    usage: &mut TokenUsage,
) -> CallOutcome {
    if call.name != "run_command" {
        return match host.run_tool(step, &call.name, &call.arguments).await {
            Some(reply) => CallOutcome::Reply(redact_secrets(&strip_ansi(&reply))),
            None => CallOutcome::Reply(format!("error: unknown tool `{}`", call.name)),
        };
    }
    let command = call.arguments["command"].as_str().unwrap_or_default();
    let reason = call.arguments["reason"].as_str().unwrap_or_default();
    if command.trim().is_empty() {
        return CallOutcome::Reply("error: empty command".into());
    }
    let rules = assistant.check_rules(command);
    let verdict = if !rules.is_allowed() || !assistant.needs_llm_review(command) {
        rules
    } else {
        host.event(StepEvent::CheckingSafety(command.to_owned()));
        let (v, review_usage) = assistant.review_with_llm_usage(command, ctx).await;
        if let Some(u) = review_usage {
            *usage += u;
        }
        v
    };
    match verdict {
        v @ Verdict::Block { .. } => {
            let text = v.to_string();
            host.event(StepEvent::Blocked {
                step,
                command,
                reason: text.clone(),
            });
            CallOutcome::Reply(format!("not run: {text}"))
        }
        Verdict::Allow => match host.approve(step, command, reason).await {
            Approval::Run => {
                let out = host.run(command).await;
                host.event(StepEvent::Ran {
                    step,
                    command,
                    output: &out,
                });
                CallOutcome::Reply(render(&out))
            }
            Approval::Skip => CallOutcome::Reply("not run: the user declined this command".into()),
            Approval::Abort => CallOutcome::Abort,
        },
    }
}

/// Runs the agent loop for `goal`, up to `max_steps` tool calls, returning
/// an [`AgentError`] carrying partial messages, executed step count, and token
/// usage if a provider call fails mid-run.
///
/// # Errors
///
/// Returns [`AgentError`] if a provider call fails, preserving progress so far.
pub async fn run_limited_with_partial(
    assistant: &Assistant<'_>,
    goal: &str,
    ctx: &Context,
    host: &mut dyn AgentHost,
    max_steps: usize,
) -> std::result::Result<Outcome, AgentError> {
    let mut req = assistant.request(
        prompts::AGENT,
        ctx,
        vec![ChatMessage::user(redact_secrets(goal))],
    );
    req.max_tokens = req.max_tokens.max(4_096);
    req.tools = vec![run_command_tool()];
    req.tools.extend(host.extra_tools());
    let mut steps = 0;
    let mut usage = TokenUsage::default();
    loop {
        host.event(StepEvent::Thinking);
        let mut turn = req.clone();
        if steps > 0
            && let Some(fresh) = host.refresh_context()
            && let Some(sys) = turn.messages.first_mut().filter(|m| m.role == Role::System)
        {
            sys.content.push_str("\n\n# Updated shell state\n");
            sys.content.push_str(&redact_secrets(&fresh));
        }
        prune_messages(&mut turn.messages, assistant.settings().max_context_tokens);
        let res = match complete_streaming_turn(assistant.provider(), turn, host).await {
            Ok(res) => res,
            Err(source) => {
                return Err(AgentError {
                    source,
                    messages: req.messages,
                    steps,
                    usage,
                });
            }
        };
        if let Some(u) = res.usage {
            usage += u;
        }
        req.messages.push(ChatMessage::assistant(
            res.content.clone(),
            res.tool_calls.clone(),
        ));
        if res.tool_calls.is_empty() {
            return Ok(Outcome {
                stop: Stop::Done,
                summary: res.content,
                messages: req.messages,
                steps,
                usage,
            });
        }
        if !res.content.trim().is_empty() {
            host.event(StepEvent::Said { text: &res.content });
        }
        for call in &res.tool_calls {
            if steps >= max_steps {
                req.messages.push(ChatMessage::tool(
                    &call.id,
                    "not run: the step limit was reached",
                ));
                continue;
            }
            steps += 1;
            match execute_tool_call(assistant, ctx, host, steps, call, &mut usage).await {
                CallOutcome::Reply(reply) => req.messages.push(ChatMessage::tool(&call.id, reply)),
                CallOutcome::Abort => {
                    req.messages
                        .push(ChatMessage::tool(&call.id, "the user stopped the agent"));
                    return Ok(Outcome {
                        stop: Stop::Aborted,
                        summary: String::new(),
                        messages: req.messages,
                        steps,
                        usage,
                    });
                }
            }
            if host.stopped() {
                return Ok(Outcome {
                    stop: Stop::Aborted,
                    summary: String::new(),
                    messages: req.messages,
                    steps,
                    usage,
                });
            }
        }
        if steps >= max_steps {
            return Ok(Outcome {
                stop: Stop::StepLimit,
                summary: format!("stopped after {max_steps} steps"),
                messages: req.messages,
                steps,
                usage,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_messages_truncates_older_tool_outputs() {
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("goal"),
            ChatMessage::tool("1", "a".repeat(2_000)),
            ChatMessage::tool("2", "b".repeat(2_000)),
            ChatMessage::tool("3", "recent"),
        ];
        prune_messages(&mut msgs, 200);
        assert_eq!(msgs[2].content, TRUNCATED_OUTPUT);
        assert_eq!(msgs[3].content, TRUNCATED_OUTPUT);
        assert_eq!(msgs[4].content, "recent");
    }
}
