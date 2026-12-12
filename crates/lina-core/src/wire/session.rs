//! One session with the engine as a pure state machine (no I/O, no clock).

use std::cmp::Reverse;
use std::collections::{BTreeSet, VecDeque};
use std::mem;

use crate::permissions::redact;
use crate::quoted::{self, Quoted};

use super::frame::{
    Ask, Body, Broken, Call, FromEngine, Open, Outcome, Read, Settled, ToEngine, Unasked, Usage,
    VERSION, Verdict, When, Words,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub enum Timer { Start, Stop }

#[derive(Clone, Debug, PartialEq)]
#[rustfmt::skip]
pub enum Event {
    Line(String), Rewrite { from: u64, lines: Vec<String>, size: u64 }, ToolCall(Call), Ask(Ask), Unasked(Unasked),
    Piece { answer: String, text: String }, Usage(Usage), Read(Read), Settled { says: u32, outcome: Outcome }, Held,
    /// Placed by `wire::kept` after [`super::pump::Handle::stop_to_sent`]: the events before it came before the stop
    /// and the ones after it after.
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub enum End {
    Closed, Malformed, UnknownFrame, Version, OutOfOrder, NoHello, Exited, Unsettled, Size, Store,
    /// Reopening on modified lines kills the engine without recording an exit so the next session sees the unfinished turn.
    Reopened,
    Engine { name: String, message: String },
}

impl End {
    #[rustfmt::skip]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Closed => "closed", Self::Malformed => "malformed", Self::UnknownFrame => "unknown_frame",
            Self::Version => "version", Self::OutOfOrder => "out_of_order", Self::NoHello => "no_hello",
            Self::Exited => "exited", Self::Unsettled => "unsettled", Self::Size => "size",
            Self::Store => "store", Self::Reopened => "reopened", Self::Engine { .. } => "engine",
        }
    }
}

#[derive(Debug, PartialEq)]
#[rustfmt::skip]
pub enum Act { Send(ToEngine), Emit(Event), Arm(Timer), Disarm, End(End) }

enum Phase {
    Starting {
        open: Box<Open>,
        lines: Vec<String>,
        said: Vec<ToEngine>,
    },
    Open,
    Ended,
}

/// Unsettled `say` and `stop` frames in send order (`say` and `settled` can cross in the pipes).
#[derive(Default)]
struct Unsettled {
    stops: VecDeque<u32>,
    says: u32,
}

impl Unsettled {
    fn idle(&self) -> bool {
        self.stops.is_empty() && self.says == 0
    }
    fn stop(&mut self) -> bool {
        if self.says == 0 {
            return false;
        }
        self.stops.push_back(mem::take(&mut self.says));
        true
    }
    fn settle(&mut self, mut says: u32) -> bool {
        let mut stopped = false;
        while let Some(before) = self.stops.front_mut() {
            let taken = says.min(*before);
            *before -= taken;
            says -= taken;
            if *before > 0 {
                return stopped;
            }
            self.stops.pop_front();
            stopped = true;
        }
        self.says = self.says.saturating_sub(says);
        stopped
    }
}

/// Outside text reaches the model only inside the quoted block, every line marked (lina#575).
fn outside(source: &str, text: &str) -> String {
    let date = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .format("%Y-%m-%d")
        .to_string();
    let origin = match source {
        "web_search" => "a web search",
        s if s.starts_with("http://") || s.starts_with("https://") => "the web",
        _ => "a tool's answer",
    };
    quoted::block(&[Quoted {
        source,
        date: &date,
        origin,
        text,
    }])
}

fn masked(given: &[String], held: &redact::Held, text: &str) -> String {
    let whole = redact::exact(given, text);
    // The block's own markers first: what the file holds masks its marker lines too, and a cut body line matches none.
    let blocks = redact::cut_key_blocks(&cut_given(given, whole));
    redact::file_content(&held.mask(&blocks), false)
}

const COLUMN_CUT: &str = "\u{2026}";

/// Mask prefixes of `given` truncated at the engine's column cap (ellipsis `…`), longest prefix first.
fn cut_given(given: &[String], mut text: String) -> String {
    for value in given {
        let ends: Vec<usize> = value.char_indices().skip(1).map(|(end, _)| end).collect();
        for start in ends.iter().rev().map(|&end| &value[..end]) {
            text = text.replace(
                &format!("{start}{COLUMN_CUT}"),
                &format!("{}{COLUMN_CUT}", redact::SECRET),
            );
        }
    }
    text
}

pub struct Session {
    phase: Phase,
    unsettled: Unsettled,
    calls: BTreeSet<String>,
    asks: BTreeSet<String>,
    /// Values from `open.env`, longest first so longer secrets are masked before substrings.
    given: Vec<String>,
    /// The next say or retry may end its turn with no words ([`Self::may_end_empty`]).
    empty_ok: bool,
}

impl Session {
    #[rustfmt::skip]
    pub fn start(open: Open, lines: Vec<String>) -> (Self, Vec<Act>) {
        let mut given: Vec<String> = open.env.0.values().cloned().collect();
        given.sort_by_key(|v| Reverse(v.len()));
        let phase = Phase::Starting { open: Box::new(open), lines, said: Vec::new() };
        let s = Self { phase, unsettled: Unsettled::default(), calls: BTreeSet::new(), asks: BTreeSet::new(), given, empty_ok: false };
        (s, vec![Act::Arm(Timer::Start)])
    }

    fn end(&mut self, end: End) -> Vec<Act> {
        self.phase = Phase::Ended;
        self.calls.clear();
        self.asks.clear();
        vec![Act::End(end)]
    }

    #[rustfmt::skip]
    pub fn frame(&mut self, frame: FromEngine) -> Vec<Act> {
        if matches!(self.phase, Phase::Ended) { return Vec::new(); }
        let emit = |e| vec![Act::Emit(e)];
        match frame {
            FromEngine::Error { name, message } => self.end(End::Engine { name, message }),
            FromEngine::Hello { version } => self.hello(version),
            _ if matches!(self.phase, Phase::Starting { .. }) => self.end(End::OutOfOrder),
            FromEngine::Line { line } => emit(Event::Line(line)),
            FromEngine::Rewrite { from, lines, size } => emit(Event::Rewrite { from, lines, size }),
            FromEngine::Piece { answer, text } => emit(Event::Piece { answer, text }),
            FromEngine::Usage(usage) => emit(Event::Usage(usage)),
            FromEngine::Held => emit(Event::Held),
            FromEngine::Read(mut read) => {
                read.source = redact::exact(&self.given, &read.source);
                if let Body::Text { text } = &mut read.body { *text = redact::exact(&self.given, text); }
                emit(Event::Read(read))
            }
            FromEngine::ToolCall(call) => { self.calls.insert(call.id.clone()); emit(Event::ToolCall(call)) }
            FromEngine::Ask(ask) => { self.asks.insert(ask.id.clone()); emit(Event::Ask(ask)) }
            FromEngine::Unasked(unasked) => emit(Event::Unasked(unasked)),
            // Masked inside Session so no engine session runs without redaction.
            FromEngine::Mask { id, texts, quote, held, .. } => {
                let quoted = quote.as_ref().map_or(0, |q| q.count);
                let texts = texts.iter().enumerate().map(|(n, t)| {
                    let text = masked(&self.given, &held, t);
                    match &quote {
                        Some(q) if n < quoted => outside(&q.source, &text),
                        _ => text,
                    }
                });
                vec![Act::Send(ToEngine::Masked { id, texts: texts.collect() })]
            }
            FromEngine::Settled(Settled { says, outcome }) => {
                self.calls.clear();
                self.asks.clear();
                let mut acts = Vec::new();
                if self.unsettled.settle(says) {
                    acts.push(if self.unsettled.stops.is_empty() { Act::Disarm } else { Act::Arm(Timer::Stop) });
                }
                acts.push(Act::Emit(Event::Settled { says, outcome }));
                acts
            }
        }
    }

    #[rustfmt::skip]
    fn hello(&mut self, version: u32) -> Vec<Act> {
        match mem::replace(&mut self.phase, Phase::Open) {
            Phase::Starting { open, lines, said } if version == VERSION => {
                let mut acts = vec![Act::Disarm];
                acts.extend(lines.into_iter().map(|line| Act::Send(ToEngine::Line { line })));
                acts.push(Act::Send(ToEngine::Open { version: VERSION, open: *open }));
                for frame in said { self.unsettled.says += 1; acts.push(Act::Send(frame)); }
                acts
            }
            Phase::Starting { .. } => self.end(End::Version),
            _ => self.end(End::OutOfOrder),
        }
    }

    pub fn broken(&mut self, broken: &Broken) -> Vec<Act> {
        match broken {
            Broken::Malformed(_) | Broken::Oversize => self.fail(End::Malformed),
            Broken::UnknownFrame(_) => self.fail(End::UnknownFrame),
        }
    }

    #[rustfmt::skip]
    pub fn say(&mut self, words: impl Into<Words>, when: When, notes: Option<String>) -> Vec<Act> {
        let Words { text, images } = words.into();
        let may_end_empty = mem::take(&mut self.empty_ok);
        self.turn(ToEngine::Say { text, images, when, notes, may_end_empty })
    }

    /// The turn the next say or retry opens may end with no words; any later one does not.
    pub fn may_end_empty(&mut self) -> Vec<Act> {
        self.empty_ok = true;
        Vec::new()
    }

    pub fn retry(&mut self, images: Option<bool>) -> Vec<Act> {
        let may_end_empty = mem::take(&mut self.empty_ok);
        self.turn(ToEngine::Retry {
            images,
            may_end_empty,
        })
    }

    #[rustfmt::skip]
    fn turn(&mut self, frame: ToEngine) -> Vec<Act> {
        match &mut self.phase {
            Phase::Ended => Vec::new(),
            Phase::Starting { said, .. } => { said.push(frame); Vec::new() }
            Phase::Open => { self.unsettled.says += 1; vec![Act::Send(frame)] }
        }
    }

    #[rustfmt::skip]
    pub fn hold(&mut self) -> Vec<Act> {
        if matches!(self.phase, Phase::Open) { vec![Act::Send(ToEngine::Hold)] } else { Vec::new() }
    }

    #[rustfmt::skip]
    pub fn counted(&mut self, id: String) -> Vec<Act> {
        if matches!(self.phase, Phase::Open) { vec![Act::Send(ToEngine::Counted { id })] } else { Vec::new() }
    }

    #[rustfmt::skip]
    pub fn stop(&mut self) -> Vec<Act> {
        match &mut self.phase {
            Phase::Starting { said, .. } if !said.is_empty() => {
                let says = u32::try_from(mem::take(said).len()).unwrap_or(u32::MAX);
                vec![Act::Emit(Event::Settled { says, outcome: Outcome::Stopped })]
            }
            Phase::Open if self.unsettled.stop() => {
                let mut acts = vec![Act::Send(ToEngine::Stop)];
                if self.unsettled.stops.len() == 1 { acts.push(Act::Arm(Timer::Stop)); }
                acts
            }
            _ => Vec::new(),
        }
    }

    #[rustfmt::skip]
    pub fn tool_result(&mut self, id: String, text: String, is_error: bool, note: Option<String>) -> Vec<Act> {
        self.calls.remove(&id).then(|| Act::Send(ToEngine::ToolResult { id, text, is_error, note })).into_iter().collect()
    }

    #[rustfmt::skip]
    pub fn verdict(&mut self, id: String, verdict: Verdict, note: Option<String>) -> Vec<Act> {
        self.asks.remove(&id).then(|| Act::Send(ToEngine::Verdict { id, verdict, note })).into_iter().collect()
    }

    pub fn output_closed(&mut self) -> Vec<Act> {
        match self.phase {
            Phase::Ended => Vec::new(),
            Phase::Starting { .. } => self.end(End::NoHello),
            Phase::Open if self.unsettled.idle() => self.end(End::Closed),
            Phase::Open => self.end(End::Exited),
        }
    }

    #[rustfmt::skip]
    pub fn fail(&mut self, end: End) -> Vec<Act> {
        if matches!(self.phase, Phase::Ended) { Vec::new() } else { self.end(end) }
    }

    pub fn hang_up(&mut self) -> Vec<Act> {
        self.fail(End::Closed)
    }

    pub fn expired(&mut self, timer: Timer) -> Vec<Act> {
        match (&self.phase, timer) {
            (Phase::Starting { .. }, Timer::Start) => self.end(End::NoHello),
            (Phase::Open, Timer::Stop) if !self.unsettled.stops.is_empty() => {
                self.end(End::Unsettled)
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use crate::wire::frame::{CommandEnv, Effort};

    fn open() -> Open { Open { system_prompt: "p".into(), tools: vec![], models: vec![], model: "m".into(), effort: Effort::None, session: "conversation".into(), mcp_servers: vec![], tool_limit: 0, result_max: 1_000, env: CommandEnv::default(), ended_lines: 0, subagents: crate::talk::subagent::LIMITS, agents: vec![] } }
    fn started(env: CommandEnv) -> Session {
        let (mut s, _) = Session::start(Open { env, ..open() }, vec![]);
        s.frame(FromEngine::Hello { version: VERSION });
        s
    }

    fn settled(says: u32, outcome: Outcome) -> FromEngine { FromEngine::Settled(Settled { says, outcome }) }

    #[test]
    fn startup_queuing_and_stop_before_hello() {
        let (mut s, _) = Session::start(open(), vec![]);
        assert!(s.say("hi", When::Now, None).is_empty());
        let acts = s.frame(FromEngine::Hello { version: VERSION });
        let sent: Vec<_> = acts.iter().filter_map(|a| match a { Act::Send(f) => Some(f), _ => None }).collect();
        assert!(matches!(sent[0], ToEngine::Open { .. }) && matches!(sent[1], ToEngine::Say { .. }) && s.stop().len() == 2);

        let (mut s, _) = Session::start(open(), vec!["stored".into()]);
        assert!(s.retry(None).is_empty());
        let acts = s.frame(FromEngine::Hello { version: VERSION });
        assert!(matches!(acts[..], [Act::Disarm, Act::Send(ToEngine::Line { .. }), Act::Send(ToEngine::Open { .. }), Act::Send(ToEngine::Retry { images: None, may_end_empty: false })]));
        assert_eq!(s.stop().len(), 2);

        // A turn that may end empty keeps that when it runs again on a fresh engine (lina#599).
        let (mut s, _) = Session::start(open(), vec!["stored".into()]);
        s.may_end_empty();
        assert!(s.retry(None).is_empty());
        let acts = s.frame(FromEngine::Hello { version: VERSION });
        assert!(matches!(acts.last(), Some(Act::Send(ToEngine::Retry { images: None, may_end_empty: true }))));

        let (mut s, _) = Session::start(open(), vec![]);
        s.retry(None); s.say("more", When::Now, None);
        assert_eq!(s.stop(), vec![Act::Emit(Event::Settled { says: 2, outcome: Outcome::Stopped })]);
        assert_eq!(s.frame(FromEngine::Hello { version: VERSION }).len(), 2);
        assert!(s.stop().is_empty());
    }

    #[test]
    fn crossing_settled_and_stop_deadlines() {
        let mut s = started(CommandEnv::default());
        s.say("one", When::Now, None); s.say("two", When::After, None);
        s.frame(settled(1, Outcome::Completed));
        assert_eq!(s.stop().len(), 2);
        s.frame(settled(1, Outcome::Stopped));
        assert!(s.stop().is_empty());

        let say_stop = || {
            let mut s = started(CommandEnv::default());
            s.say("one", When::Now, None); s.stop(); s.say("two", When::Now, None);
            s
        };
        let mut s = started(CommandEnv::default());
        s.say("one", When::Now, None); s.say("two", When::Now, None); s.stop();
        assert!(!s.frame(settled(1, Outcome::Completed)).contains(&Act::Disarm));
        assert_eq!(s.expired(Timer::Stop), vec![Act::End(End::Unsettled)]);

        let mut s = say_stop();
        assert!(s.frame(settled(1, Outcome::Stopped)).contains(&Act::Disarm));
        assert!(s.expired(Timer::Stop).is_empty() && s.stop().len() == 2);

        let mut s = say_stop();
        assert_eq!(s.stop(), vec![Act::Send(ToEngine::Stop)]);
        assert!(s.stop().is_empty());
        assert!(s.frame(settled(1, Outcome::Stopped)).contains(&Act::Arm(Timer::Stop)));
        assert_eq!(s.expired(Timer::Stop), vec![Act::End(End::Unsettled)]);
    }

    #[test]
    fn masking_and_column_cut_redaction() {
        let mut s = started(CommandEnv::default());
        let mask_frame = |s: &mut Session, texts: Vec<String>| s.frame(FromEngine::Mask { id: "m1".into(), texts, quote: None, files: Vec::new(), held: redact::Held::default() });
        let url = "db postgres://reader:synthetic-pass@db.example/app";
        assert_eq!(mask_frame(&mut s, vec!["plain".into(), url.into()]), vec![Act::Send(ToEngine::Masked { id: "m1".into(), texts: vec!["plain".into(), "db postgres://reader:***@db.example/app".into()] })]);
        let mut s = started(CommandEnv([("DEPLOY_TOKEN".into(), "invented-token-77".into())].into()));
        assert_eq!(mask_frame(&mut s, vec!["token invented-token-77 set".into()]), vec![Act::Send(ToEngine::Masked { id: "m1".into(), texts: vec![format!("token {} set", redact::SECRET)] })]);
        let given = ["invented-token-77".to_owned()];
        let mask = format!("{}\u{2026}", redact::SECRET);
        for (input, exp) in [
            ("x=invented-to\u{2026}\nplan\u{2026}", format!("x={mask}\nplan\u{2026}")),
            ("ai\u{2026} an\u{2026}", format!("a{mask} an\u{2026}")),
            ("invented-token-7\u{2026}", mask.clone()),
        ] {
            assert_eq!(masked(&given, &redact::Held::default(), input), exp);
        }
        for before in ["", "x ", "abc", "123", "x=", "\u{e9}"] {
            assert_eq!(masked(&given, &redact::Held::default(), &format!("{before}invented-to\u{2026}")), format!("{before}{mask}"));
        }
        // A block's body line the engine cut at its column cap is masked by the block's markers, also when the file the
        // text came from is known (lina#297).
        let (begin, end) = (["-----BEGIN ", "PRIVATE KEY-----"].concat(), ["-----END ", "PRIVATE KEY-----"].concat());
        let body = "c3ludGhldGljIGtleSBib2R5IGxpbmUgdGhhdCBpcyBsb25n";
        let held = redact::Held::of(&format!("{begin}\n{body}\n{end}\n"));
        let shown = format!("1:{begin}\n2:{}\u{2026}\n3:{end}", &body[..20]);
        let out = masked(&[], &held, &shown);
        assert!(!out.contains(&body[..20]), "{out}");
        let utf8 = ["\u{c9}t\u{e9}-secret-\u{4e16}\u{754c}".to_owned()];
        for (input, exp) in [("ab\u{c9}t\u{e9}-secret-\u{4e16}\u{2026}", format!("ab{mask}")), ("xx\u{c9}\u{2026}", format!("xx{mask}"))] {
            assert_eq!(masked(&utf8, &redact::Held::default(), input), exp);
        }
    }

    #[test]
    fn protocol_errors_open_ids_and_ended_state() {
        let call = |id: &str| Call { id: id.into(), call: "call_1".into(), tool: "t".into(), arguments: Default::default(), subagent: false };
        let (mut s, _) = Session::start(open(), vec![]);
        assert_eq!(s.frame(FromEngine::ToolCall(call("c1"))), vec![Act::End(End::OutOfOrder)]);
        let mut s = started(CommandEnv::default());
        assert_eq!(s.frame(FromEngine::Hello { version: VERSION }), vec![Act::End(End::OutOfOrder)]);

        let mut s = started(CommandEnv::default());
        assert!(s.tool_result("c1".into(), "x".into(), false, None).is_empty());
        s.frame(FromEngine::ToolCall(call("c1")));
        s.frame(FromEngine::Ask(Ask {
            id: "a1".into(), call: "call_2".into(), tool: "t".into(), arguments: Default::default(),
            tier: crate::wire::frame::Tier::Read, targets: None, server: None, subagent: false, search: false,
        }));
        assert_eq!(s.tool_result("c1".into(), "x".into(), false, None).len(), 1);
        assert!(s.tool_result("c1".into(), "x".into(), false, None).is_empty());
        assert!(s.verdict("c1".into(), Verdict::Allow, None).is_empty());
        assert_eq!(s.verdict("a1".into(), Verdict::Allow, None).len(), 1);

        let mut s = started(CommandEnv::default());
        assert!(s.stop().is_empty());
        assert_eq!(s.hang_up(), vec![Act::End(End::Closed)]);
        assert!(s.frame(FromEngine::Hello { version: VERSION }).is_empty());
        assert!(s.say("hi", When::Now, None).is_empty());
        assert!(s.output_closed().is_empty());
    }
}
