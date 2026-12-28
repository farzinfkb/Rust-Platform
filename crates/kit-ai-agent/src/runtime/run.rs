//! The loop: ask, run the tools, ask again.

use std::{collections::HashSet, fmt, pin::pin, time::Duration};

use futures_util::{
    future::{Either, select},
    stream::{FuturesUnordered, StreamExt},
};
use ports::llm_chat::{
    CallMeta, ChatError, ChatMessage, ChatOptions, ChatRequest, ChatResponse, ChatStop,
    LlmChatPort, ModelSelector, ToolCall, ToolResult, ToolSpec,
};
use tokio::time::{Instant, sleep, sleep_until};

use super::{
    abort::{AbortSignal, Aborter},
    outcome::{ActionRecord, AgentError, AgentRun, AgentUsage, Cause},
    tool::{AgentTool, Offered, ToolFailure, ToolOutcome, ToolRegistry},
};

/// How long a run may take when nothing says otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// No run takes longer, whatever a tool or a caller asks for.
pub const MAX_TIMEOUT: Duration = Duration::from_hours(1);
/// How many steps a run may have with a tool that needs them and names no number.
pub const DEFAULT_STEPS: u32 = 4;
/// How many tools one answer may call. An answer with more is not run.
pub const MAX_CALLS: usize = 32;
/// How long tools that are under way at the deadline may still take.
pub const SETTLE: Duration = Duration::from_secs(5);
/// The pause before a call that a provider could not take right now is made once more.
pub const RETRY_AFTER: Duration = Duration::from_secs(2);
/// What the log says of a tool that the deadline kept from starting.
pub const TOOL_TIMED_OUT: &str = "Not done: the run ran out of time";
/// What the log says of a tool that did not end in time. It may have changed something.
pub const TOOL_UNFINISHED: &str = "Not known: it did not end in time";

/// A turn to run.
#[derive(Clone)]
#[non_exhaustive]
pub struct AgentSpec {
    /// The model and what to use instead of it.
    pub model: ModelSelector,
    /// For whom and for what.
    pub meta: CallMeta,
    /// Instructions of the application. Words of other people go in through [`crate::core::untrusted_block`].
    pub system: String,
    /// The conversation.
    pub messages: Vec<ChatMessage>,
    /// Upper bound of the tokens of each answer.
    pub max_tokens: u32,
    /// Settings of the calls.
    pub options: ChatOptions,
    /// How long all of it may take. An offered tool can make it longer.
    pub timeout: Duration,
}

impl AgentSpec {
    /// A turn of [`DEFAULT_TIMEOUT`] without instructions. Set the other fields afterwards.
    #[must_use]
    pub fn new(
        model: ModelSelector,
        meta: CallMeta,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
    ) -> Self {
        AgentSpec {
            model,
            meta,
            system: String::new(),
            messages,
            max_tokens,
            options: ChatOptions::default(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Redacted: the instructions can have words of a conversation too.
impl fmt::Debug for AgentSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentSpec")
            .field("model", &self.model)
            .field("meta", &self.meta)
            .field("system_bytes", &self.system.len())
            .field("messages", &self.messages.len())
            .field("max_tokens", &self.max_tokens)
            .field("options", &self.options)
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// Runs a turn on [`AgentSpec::model`]. Its fallbacks are for the port, which takes them when a provider does not answer.
///
/// # Errors
///
/// [`AgentError`]. It says what the tools did before the failure.
pub async fn run<C: Sync + ?Sized>(
    llm: &dyn LlmChatPort,
    tools: &ToolRegistry<C>,
    ctx: &C,
    spec: AgentSpec,
) -> Result<AgentRun, Box<AgentError>> {
    run_since(llm, tools, ctx, spec, Instant::now()).await
}

/// [`run`] of a turn that `began` before: its time counts from then.
async fn run_since<C: Sync + ?Sized>(
    llm: &dyn LlmChatPort,
    tools: &ToolRegistry<C>,
    ctx: &C,
    spec: AgentSpec,
    began: Instant,
) -> Result<AgentRun, Box<AgentError>> {
    let started = Instant::now();
    let mut log = Log::default();
    let ended = go(llm, tools, ctx, spec, began, &mut log).await;
    let duration = started.elapsed();
    let Log {
        actions,
        usage,
        route,
        served_model,
        stops,
        wrote,
    } = log;
    match ended {
        Ok(last) => Ok(AgentRun {
            text: last.text(),
            stop: last.stop,
            actions,
            usage,
            route,
            served_model,
            duration,
            stops,
        }),
        Err(cause) => Err(Box::new(AgentError {
            cause,
            actions,
            usage,
            route,
            served_model,
            duration,
            stops,
            wrote,
        })),
    }
}

/// [`run`], and once more on the next model when [`AgentError::may_try_another`]. That is the one after the model that
/// answered last, for the port may have moved on by itself. When none has answered, a model that the port has tried in the
/// first run can be asked again. Usage and actions of both runs are added. They have
/// [`AgentSpec::timeout`] together.
///
/// # Errors
///
/// [`AgentError`] of the last run, with what the first one did and used.
pub async fn run_on<C: Sync + ?Sized>(
    llm: &dyn LlmChatPort,
    tools: &ToolRegistry<C>,
    ctx: &C,
    spec: AgentSpec,
) -> Result<AgentRun, Box<AgentError>> {
    let began = Instant::now();
    let first = match run_since(llm, tools, ctx, spec.clone(), began).await {
        Err(e) if e.may_try_another() => e,
        ended => return ended,
    };
    let Some(model) = after(&spec.model, first.route.as_deref()) else {
        return Err(first);
    };
    let spec = AgentSpec { model, ..spec };
    first.then(run_since(llm, tools, ctx, spec, began).await)
}

/// The models after the one that answered. Without an answer, or with one of a model that was not asked for, those after
/// the first.
fn after(model: &ModelSelector, answered: Option<&str>) -> Option<ModelSelector> {
    let at = answered.and_then(|route| model.fallbacks.iter().position(|f| f == route));
    let mut rest = model
        .fallbacks
        .iter()
        .skip(at.map_or(0, |i| i + 1))
        .cloned();
    Some(ModelSelector {
        route: rest.next()?,
        fallbacks: rest.collect(),
    })
}

/// What a run keeps whether it ends well or not.
#[derive(Default)]
struct Log {
    actions: Vec<ActionRecord>,
    usage: AgentUsage,
    route: Option<String>,
    served_model: Option<String>,
    stops: Vec<String>,
    wrote: bool,
}

/// What does not change during a run.
struct Turn<'a, C: ?Sized> {
    ctx: &'a C,
    offered: Vec<Offered<'a, C>>,
    deadline: Instant,
    aborter: Aborter,
    abort: AbortSignal,
}

async fn go<C: Sync + ?Sized>(
    llm: &dyn LlmChatPort,
    tools: &ToolRegistry<C>,
    ctx: &C,
    spec: AgentSpec,
    began: Instant,
    log: &mut Log,
) -> Result<ChatResponse, Cause> {
    let offered = tools.offered(ctx);
    let time = offered
        .iter()
        .filter_map(|o| o.traits.timeout)
        .fold(spec.timeout, Duration::max)
        .min(MAX_TIMEOUT);
    let steps = offered
        .iter()
        .filter(|o| o.traits.steps)
        .map(|o| o.traits.max_steps.unwrap_or(DEFAULT_STEPS))
        .fold(1, u32::max);
    let (aborter, abort) = AbortSignal::new();
    let turn = Turn {
        ctx,
        offered,
        deadline: began + time,
        aborter,
        abort,
    };

    let mut request = ChatRequest::new(spec.model.route, spec.meta, spec.messages, spec.max_tokens);
    request.model.fallbacks = spec.model.fallbacks;
    request.system = spec.system;
    request.options = spec.options;
    request.tools = turn
        .offered
        .iter()
        .map(|o| o.spec.clone())
        .collect::<Vec<ToolSpec>>();

    let mut step = 1;
    loop {
        let answer = turn.ask(llm, &request).await?;
        log.usage = log.usage.add(&answer.usage.into());
        log.route = Some(answer.route.clone());
        log.served_model.clone_from(&answer.served_model);

        let calls = turn.calls(&answer)?;
        if calls.is_empty() {
            return Ok(answer);
        }
        let results = turn.run_tools(&calls, log).await?;
        if step >= steps || !log.stops.is_empty() {
            return Ok(answer);
        }
        step += 1;
        request.messages.push(ChatMessage::assistant(answer.parts));
        request.messages.push(ChatMessage::tool_results(results));
    }
}

impl<C: Sync + ?Sized> Turn<'_, C> {
    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Asks the model, once more when the provider could not take the call right now.
    async fn ask(
        &self,
        llm: &dyn LlmChatPort,
        request: &ChatRequest,
    ) -> Result<ChatResponse, Cause> {
        match self.ask_once(llm, request).await {
            Err(Cause::Chat(e)) if is_passing(&e) && self.left() > RETRY_AFTER => {
                sleep(RETRY_AFTER).await;
                self.ask_once(llm, request).await
            }
            answer => answer,
        }
    }

    async fn ask_once(
        &self,
        llm: &dyn LlmChatPort,
        request: &ChatRequest,
    ) -> Result<ChatResponse, Cause> {
        let left = self.left();
        if left.is_zero() {
            return Err(Cause::OutOfTime);
        }
        let mut request = request.clone();
        let own = request.options.timeout.unwrap_or(left);
        request.options.timeout = Some(own.min(left));
        match select(pin!(llm.chat(request)), pin!(sleep(left))).await {
            Either::Left((answer, _)) => answer.map_err(Cause::Chat),
            Either::Right(_) => Err(Cause::OutOfTime),
        }
    }

    /// The calls of an answer with their tools, or an error when one of them cannot be run: then none is.
    fn calls<'r>(&self, answer: &'r ChatResponse) -> Result<Vec<Asked<'_, 'r, C>>, Cause> {
        let calls: Option<Vec<_>> = answer
            .tool_calls()
            .map(|call| {
                let offered = self.offered.iter().find(|o| o.spec.name == call.name)?;
                offered.tool.accepts(&call.input).then_some(Asked {
                    call,
                    tool: offered.tool,
                    stops: offered.traits.stops_turn,
                })
            })
            .collect();
        let calls = calls.ok_or(Cause::BadToolCall)?;
        // An answer that was cut off can have a whole input that says something else than the model meant.
        let whole = !matches!(
            answer.stop,
            ChatStop::InvalidToolInput | ChatStop::MaxTokens | ChatStop::Refusal
        );
        // A provider takes one result for each id, so of two calls with the same one it would refuse the next question.
        let ids: HashSet<_> = calls.iter().map(|asked| &asked.call.id).collect();
        let twice = ids.len() != calls.len();
        if calls.len() > MAX_CALLS || twice || !(whole || calls.is_empty()) {
            return Err(Cause::BadToolCall);
        }
        Ok(calls)
    }

    /// Runs the calls of one answer at the same time and writes down what they did.
    async fn run_tools(
        &self,
        calls: &[Asked<'_, '_, C>],
        log: &mut Log,
    ) -> Result<Vec<ToolResult>, Cause> {
        let mut ends: Vec<Option<End>> = Vec::new();
        ends.resize_with(calls.len(), || None);
        let mut late = false;
        {
            let mut going: FuturesUnordered<_> = calls
                .iter()
                .enumerate()
                .map(|(i, asked)| async move { (i, self.call(asked).await) })
                .collect();
            let mut all = pin!(async {
                while let Some((i, end)) = going.next().await {
                    if let Some(slot) = ends.get_mut(i) {
                        *slot = Some(end);
                    }
                }
            });
            let over = pin!(sleep_until(self.deadline));
            if let Either::Right(_) = select(all.as_mut(), over).await {
                late = true;
                self.aborter.abort();
                select(all, pin!(sleep(SETTLE))).await;
            }
        }

        let mut results = Vec::with_capacity(calls.len());
        let mut partial = false;
        for (asked, end) in calls.iter().zip(ends) {
            let call = asked.call;
            let mut ends_turn = asked.stops;
            let (text, is_error) = match end {
                Some(End::Ran(Ok(outcome))) => {
                    log.actions.extend(outcome.action);
                    ends_turn |= outcome.ends_turn;
                    (outcome.text, false)
                }
                Some(End::Ran(Err(ToolFailure::Failed(message)))) => {
                    log.actions.push(ActionRecord::of(call, false, &message));
                    (message, true)
                }
                Some(End::Ran(Err(ToolFailure::PartialWrite { done, message }))) => {
                    partial = true;
                    let what = format!("{done}, then failed: {message}");
                    log.actions.push(ActionRecord::of(call, false, what));
                    (message, true)
                }
                Some(End::NotStarted) => {
                    late = true;
                    log.actions
                        .push(ActionRecord::of(call, false, TOOL_TIMED_OUT));
                    (TOOL_TIMED_OUT.to_owned(), true)
                }
                None => {
                    log.wrote = true;
                    log.actions
                        .push(ActionRecord::of(call, false, TOOL_UNFINISHED));
                    (TOOL_UNFINISHED.to_owned(), true)
                }
            };
            if ends_turn {
                log.stops.push(call.name.clone());
            }
            results.push(ToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                text,
                is_error,
            });
        }
        log.wrote |= partial;
        match (partial, late) {
            (true, _) => Err(Cause::PartialWrite),
            (_, true) => Err(Cause::OutOfTime),
            _ => Ok(results),
        }
    }

    async fn call(&self, asked: &Asked<'_, '_, C>) -> End {
        if self.left().is_zero() {
            return End::NotStarted;
        }
        End::Ran(asked.tool.call(self.ctx, asked.call, &self.abort).await)
    }
}

/// A call that can be run.
struct Asked<'t, 'r, C: ?Sized> {
    call: &'r ToolCall,
    tool: &'t dyn AgentTool<C>,
    stops: bool,
}

enum End {
    Ran(Result<ToolOutcome, ToolFailure>),
    NotStarted,
}

/// Whether the same call can work a moment later.
fn is_passing(error: &ChatError) -> bool {
    match error {
        ChatError::Busy
        | ChatError::Timeout
        | ChatError::Transport
        | ChatError::KeysUnavailable => true,
        ChatError::Provider(status) => matches!(status, 408 | 409 | 429 | 500..),
        _ => false,
    }
}
