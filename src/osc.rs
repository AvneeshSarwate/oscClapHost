//! OSC addresses to what they mean. README.md lists them.
use crate::render::{Ev, EvKind};
use rosc::{OscMessage, OscType};

/// Which plugin, or which end of the graph.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// No track named: the first one.
    First,
    Track(String),
    Fx(String, String),
    Master,
    MasterFx(String),
}

/// A parameter as a message names it.
#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Id(u32),
    Name(String),
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Notes, expressions, MIDI.
    Event(Ev),
    ParamSet(Vec<(Param, f64)>),
    ParamMod { param: Param, ev: Ev },
    Gain(f64),
    Bypass(bool),
    Data(Vec<u8>),
    /// Meters to whoever asks, about 30 times a second.
    Watch(bool),
}

#[derive(Debug, Clone)]
pub enum Message {
    To(Target, Action),
    AllNotesOff,
    Tempo(f64),
    /// JSON, and what to put in the answer.
    GraphSet(String, i32),
    GraphLoad(String, i32),
    GraphGet,
    Status,
    DumpPatchState,
}

pub fn parse(msg: &OscMessage) -> Result<Message, String> {
    let args = &msg.args[..];
    let parts: Vec<&str> = msg.addr.split('/').skip(1).collect();
    let bad = || format!("{}: bad arguments {:?}", msg.addr, args);
    Ok(match &parts[..] {
        ["patchState"] => Message::DumpPatchState,
        ["tempo"] => Message::Tempo(float(args, 0).filter(|t| *t > 0.0).ok_or_else(bad)?),
        ["notes", "off"] => Message::AllNotesOff,
        ["graph", "get"] => Message::GraphGet,
        ["status"] => Message::Status,
        ["graph", "set"] => Message::GraphSet(text(args, 0).ok_or_else(bad)?, int(args, 1).unwrap_or(0)),
        ["graph", "load"] => Message::GraphLoad(text(args, 0).ok_or_else(bad)?, int(args, 1).unwrap_or(0)),
        ["track", track, "fx", fx, rest @ ..] => Message::To(Target::Fx(track.to_string(), fx.to_string()), action(rest, args).ok_or_else(bad)?),
        ["track", track, rest @ ..] => Message::To(Target::Track(track.to_string()), action(rest, args).ok_or_else(bad)?),
        ["master", "fx", fx, rest @ ..] => Message::To(Target::MasterFx(fx.to_string()), action(rest, args).ok_or_else(bad)?),
        ["master", rest @ ..] => Message::To(Target::Master, action(rest, args).ok_or_else(bad)?),
        rest => Message::To(Target::First, action(rest, args).ok_or_else(|| format!("{}: unknown address, or bad arguments {args:?}", msg.addr))?),
    })
}

fn action(parts: &[&str], args: &[OscType]) -> Option<Action> {
    let note = |kind, key: usize, channel: usize, port: usize, missing: i32, id: u32, value: f64| {
        let part = |at| int(args, at).unwrap_or(missing) as i16;
        Some(Action::Event(Ev { kind, note_id: int(args, 0)?, key: part(key), channel: part(channel), port: part(port), id, value }))
    };
    match parts {
        ["note", "on"] => {
            int(args, 1)?;
            note(EvKind::NoteOn, 1, 3, 4, 0, 0, float(args, 2)?)
        }
        ["note", "off"] => {
            int(args, 1)?;
            note(EvKind::NoteOff, 1, 3, 4, 0, 0, float(args, 2).unwrap_or(0.0))
        }
        ["note", "choke"] => note(EvKind::Choke, 1, 2, 3, -1, 0, 0.0),
        ["note", "expr"] => {
            let id = match args.get(1)? {
                OscType::String(name) => ["volume", "pan", "tuning", "vibrato", "expression", "brightness", "pressure"].iter().position(|n| n == name)? as u32,
                _ => u32::try_from(int(args, 1)?).ok().filter(|id| *id <= 6)?,
            };
            note(EvKind::Expression, 3, 4, 5, -1, id, float(args, 2)?)
        }
        ["notes", "off"] => Some(Action::Event(Ev::all_off())),
        ["midi"] => {
            let bytes: Vec<u8> = match args.first()? {
                OscType::Blob(bytes) => bytes.clone(),
                OscType::Midi(m) => vec![m.status, m.data1, m.data2],
                _ => (0..args.len().min(3)).map(|i| int(args, i).map(|v| v as u8)).collect::<Option<_>>()?,
            };
            let at = |i: usize| u32::from(*bytes.get(i).unwrap_or(&0));
            Some(Action::Event(Ev { kind: EvKind::Midi, id: at(0) | at(1) << 8 | at(2) << 16, ..Ev::all_off() }))
        }
        ["param", "set"] => {
            if args.is_empty() || args.len() % 2 != 0 {
                return None;
            }
            (0..args.len()).step_by(2).map(|i| Some((param(args, i)?, float(args, i + 1)?))).collect::<Option<Vec<_>>>().map(Action::ParamSet)
        }
        ["param", "mod"] => {
            let note_id = int(args, 0)?;
            let part = |at| if note_id < 0 { -1 } else { int(args, at).unwrap_or(-1).max(-1) as i16 };
            let ev = Ev { kind: EvKind::ParamMod, note_id: note_id.max(-1), key: part(3), channel: part(4), port: part(5), id: 0, value: float(args, 2)? };
            Some(Action::ParamMod { param: param(args, 1)?, ev })
        }
        ["gain"] => float(args, 0).map(Action::Gain),
        ["bypass"] => int(args, 0).map(|v| Action::Bypass(v != 0)),
        ["data"] => match args.first()? {
            OscType::Blob(bytes) => Some(Action::Data(bytes.clone())),
            _ => None,
        },
        ["meters"] => int(args, 0).map(|v| Action::Watch(v != 0)),
        _ => None,
    }
}

fn param(args: &[OscType], at: usize) -> Option<Param> {
    match args.get(at)? {
        OscType::String(name) => Some(Param::Name(name.clone())),
        _ => int(args, at).map(|v| Param::Id(v as u32)),
    }
}
fn text(args: &[OscType], at: usize) -> Option<String> {
    match args.get(at)? {
        OscType::String(text) => Some(text.clone()),
        OscType::Blob(bytes) => String::from_utf8(bytes.clone()).ok(),
        _ => None,
    }
}
fn int(args: &[OscType], at: usize) -> Option<i32> {
    match args.get(at)? {
        OscType::Int(v) => Some(*v),
        OscType::Long(v) => Some(*v as i32),
        OscType::Float(v) => Some(*v as i32),
        OscType::Double(v) => Some(*v as i32),
        OscType::Bool(v) => Some(*v as i32),
        _ => None,
    }
}
fn float(args: &[OscType], at: usize) -> Option<f64> {
    match args.get(at)? {
        OscType::Double(v) => Some(*v),
        OscType::Float(v) => Some(*v as f64),
        OscType::Int(v) => Some(*v as f64),
        OscType::Long(v) => Some(*v as f64),
        _ => None,
    }
    .filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(addr: &str, args: Vec<OscType>) -> Result<Message, String> {
        parse(&OscMessage { addr: addr.into(), args })
    }

    #[test]
    fn single_plugin_addresses_still_work() {
        let Ok(Message::To(Target::First, Action::Event(ev))) = at("/note/on", vec![1.into(), 60.into(), 0.5f32.into()]) else { panic!() };
        assert_eq!((ev.kind, ev.note_id, ev.key, ev.channel, ev.port, ev.value), (EvKind::NoteOn, 1, 60, 0, 0, 0.5));
        let Ok(Message::To(Target::First, Action::ParamMod { param, ev })) = at("/param/mod", vec![(-1).into(), 7.into(), 0.5f32.into(), 60.into()]) else { panic!() };
        assert_eq!((param, ev.note_id, ev.key), (Param::Id(7), -1, -1));
        let Ok(Message::To(_, Action::Event(ev))) = at("/note/choke", vec![4.into()]) else { panic!() };
        assert_eq!((ev.key, ev.channel, ev.port), (-1, -1, -1));
    }

    #[test]
    fn addresses_of_a_graph() {
        assert!(matches!(at("/track/a/fx/b/param/set", vec!["time".into(), 3.into(), 1.into(), 0.5f32.into()]),
            Ok(Message::To(Target::Fx(t, f), Action::ParamSet(v))) if t == "a" && f == "b" && v.len() == 2 && v[0].0 == Param::Name("time".into())));
        assert!(matches!(at("/master/gain", vec![0.5f32.into()]), Ok(Message::To(Target::Master, Action::Gain(_)))));
        assert!(matches!(at("/track/a/note/expr", vec![1.into(), "tuning".into(), 2.into()]), Ok(Message::To(_, Action::Event(ev))) if ev.id == 2));
    }

    #[test]
    fn bad_messages_are_errors() {
        for (addr, args) in [("/note/on", vec![1.into()]), ("/param/set", vec![1.into()]), ("/nope", vec![]), ("/param/set", vec![1.into(), f32::NAN.into()])] {
            assert!(at(addr, args).is_err(), "{addr}");
        }
    }
}
