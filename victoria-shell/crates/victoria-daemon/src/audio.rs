//! PulseAudio / PipeWire-pulse through libpulse.
//!
//! The threaded mainloop owns its own thread. Callbacks never touch the
//! context: they only post an [`AudioEvent`] to the calloop channel. Every
//! operation on the context is issued from the main thread with the mainloop
//! lock held, so there is exactly one writer. Subscription events are
//! coalesced (one refresh in flight, one queued at most).
//!
//! `stop()` disconnects the context, stops the mainloop and joins its thread:
//! no FD, thread or timer survives the 1 → 0 transition.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::subscribe::InterestMaskSet;
use pulse::context::{Context, FlagSet, State};
use pulse::mainloop::threaded::Mainloop;
use pulse::volume::{ChannelVolumes, Volume};
use serde::Serialize;
use serde_json::{json, Value};
use smithay_client_toolkit::reexports::calloop::channel::Sender;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::RegistrationToken;
use victoria_common::ipc::{AudioId, AudioTarget, ErrorBody, ErrorCode};

use crate::server::Responder;
use crate::App;

/// Retry delay after the server went away while audio is still wanted.
pub const RECONNECT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Device {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub volume: f64,
    pub mute: bool,
    pub default: bool,
    /// Sources only: this is the monitor of a sink.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub monitor: bool,
    #[serde(skip)]
    pub channels: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Stream {
    pub index: u32,
    pub name: String,
    pub app: String,
    /// Theme icon of the application (`application.icon_name`, else the
    /// binary name), for the mixer.
    pub icon_name: String,
    pub device: u32,
    pub volume: f64,
    pub mute: bool,
    #[serde(skip)]
    pub channels: u8,
}

/// `application.icon_name`, `media.icon_name`, then the process binary.
fn stream_icon(props: &libpulse_binding::proplist::Proplist) -> String {
    icon_from(|k| props.get_str(k))
}
fn icon_from(get: impl Fn(&str) -> Option<String>) -> String {
    [
        "application.icon_name",
        "media.icon_name",
        "application.process.binary",
    ]
    .iter()
    .filter_map(|k| get(k))
    .map(|v| v.trim().to_owned())
    .find(|v| !v.is_empty() && !v.contains('/') && v.len() <= 128)
    .unwrap_or_default()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AudioState {
    pub ready: bool,
    pub sinks: Vec<Device>,
    pub sources: Vec<Device>,
    pub sink_inputs: Vec<Stream>,
    pub source_outputs: Vec<Stream>,
    pub default_sink: String,
    pub default_source: String,
}

impl AudioState {
    pub fn default_sink(&self) -> Option<&Device> {
        self.sinks.iter().find(|d| d.default)
    }

    pub fn default_source(&self) -> Option<&Device> {
        self.sources.iter().find(|d| d.default)
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    fn mark_defaults(&mut self) {
        for d in &mut self.sinks {
            d.default = d.name == self.default_sink;
        }
        for d in &mut self.sources {
            d.default = d.name == self.default_source;
        }
    }

    /// Resolve `(target, id)` to `(index, channels)`.
    pub fn resolve(&self, target: AudioTarget, id: AudioId) -> Option<(u32, u8)> {
        let pick_dev = |list: &[Device]| match id {
            AudioId::Default => list
                .iter()
                .find(|d| d.default)
                .map(|d| (d.index, d.channels)),
            AudioId::Index(i) => list
                .iter()
                .find(|d| d.index == i)
                .map(|d| (d.index, d.channels)),
        };
        let pick_stream = |list: &[Stream]| match id {
            AudioId::Default => None,
            AudioId::Index(i) => list
                .iter()
                .find(|s| s.index == i)
                .map(|s| (s.index, s.channels)),
        };
        match target {
            AudioTarget::Sink => pick_dev(&self.sinks),
            AudioTarget::Source => pick_dev(&self.sources),
            AudioTarget::SinkInput => pick_stream(&self.sink_inputs),
            AudioTarget::SourceOutput => pick_stream(&self.source_outputs),
        }
    }
}

/// Linear 0..1 (100% = `Volume::NORMAL`), clamped: the bar never boosts.
pub fn to_fraction(v: Volume) -> f64 {
    (v.0 as f64 / Volume::NORMAL.0 as f64).clamp(0.0, 1.0)
}

pub fn from_fraction(value: f64) -> Volume {
    let v = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    Volume((v * Volume::NORMAL.0 as f64).round() as u32)
}

fn uniform(channels: u8, value: f64) -> ChannelVolumes {
    let mut cv = ChannelVolumes::default();
    cv.set(channels.max(1), from_fraction(value));
    cv
}

#[derive(Debug)]
pub enum AudioEvent {
    /// The context changed state (read it under the lock).
    State,
    /// Something changed on the server.
    Changed,
    /// A refresh finished.
    Snapshot(Box<AudioState>),
    Reply(Responder, Result<Value, ErrorBody>),
}

/// Collects the five list queries of one refresh.
struct Partial {
    state: AudioState,
    remaining: u8,
    failed: bool,
}

struct Live {
    mainloop: Mainloop,
    context: Context,
}

pub struct AudioHandle {
    events: Sender<AudioEvent>,
    live: Option<Live>,
    pub state: AudioState,
    refreshing: bool,
    queued: bool,
    wanted: bool,
    reconnect: Option<RegistrationToken>,
    pub connects: u64,
}

impl AudioHandle {
    pub fn new(events: Sender<AudioEvent>) -> Self {
        Self {
            events,
            live: None,
            state: AudioState::default(),
            refreshing: false,
            queued: false,
            wanted: false,
            reconnect: None,
            connects: 0,
        }
    }

    pub fn running(&self) -> bool {
        self.live.is_some()
    }

    pub fn threads(&self) -> usize {
        self.live.is_some() as usize
    }

    pub fn start(&mut self) {
        self.wanted = true;
        if self.live.is_some() {
            return;
        }
        let Some(mut mainloop) = Mainloop::new() else {
            return;
        };
        let Some(mut context) = Context::new(&mainloop, "victoria") else {
            return;
        };
        let tx = self.events.clone();
        context.set_state_callback(Some(Box::new(move || {
            let _ = tx.send(AudioEvent::State);
        })));
        let tx = self.events.clone();
        context.set_subscribe_callback(Some(Box::new(move |_, _, _| {
            let _ = tx.send(AudioEvent::Changed);
        })));
        if context.connect(None, FlagSet::NOAUTOSPAWN, None).is_err() {
            return;
        }
        if mainloop.start().is_err() {
            context.disconnect();
            return;
        }
        self.connects += 1;
        self.live = Some(Live { mainloop, context });
    }

    pub fn stop(&mut self) {
        self.wanted = false;
        self.teardown();
        self.state = AudioState::default();
    }

    fn teardown(&mut self) {
        if let Some(mut live) = self.live.take() {
            live.mainloop.lock();
            live.context.set_state_callback(None);
            live.context.set_subscribe_callback(None);
            live.context.disconnect();
            live.mainloop.unlock();
            // Joins the mainloop thread.
            live.mainloop.stop();
            drop(live.context);
            drop(live.mainloop);
        }
        self.refreshing = false;
        self.queued = false;
    }

    /// Run `f` with the mainloop locked (main thread only).
    fn with_context<R>(&mut self, f: impl FnOnce(&mut Context) -> R) -> Option<R> {
        let live = self.live.as_mut()?;
        live.mainloop.lock();
        let out = f(&mut live.context);
        live.mainloop.unlock();
        Some(out)
    }

    fn context_state(&mut self) -> Option<State> {
        self.with_context(|c| c.get_state())
    }

    fn refresh(&mut self) {
        if self.refreshing {
            self.queued = true;
            return;
        }
        self.refreshing = true;
        let tx = self.events.clone();
        let partial = Arc::new(Mutex::new(Partial {
            state: AudioState {
                ready: true,
                ..AudioState::default()
            },
            remaining: 5,
            failed: false,
        }));
        let done = {
            let partial = partial.clone();
            move |failed: bool| {
                let Ok(mut p) = partial.lock() else { return };
                p.failed |= failed;
                p.remaining = p.remaining.saturating_sub(1);
                if p.remaining == 0 {
                    let mut state = std::mem::take(&mut p.state);
                    state.mark_defaults();
                    let _ = tx.send(AudioEvent::Snapshot(Box::new(state)));
                }
            }
        };
        let issued = self.with_context(move |ctx| {
            let intro = ctx.introspect();
            let (p, d) = (partial.clone(), done.clone());
            drop(intro.get_server_info(move |info| {
                if let Ok(mut p) = p.lock() {
                    p.state.default_sink =
                        info.default_sink_name.as_deref().unwrap_or("").to_owned();
                    p.state.default_source =
                        info.default_source_name.as_deref().unwrap_or("").to_owned();
                }
                d(false);
            }));
            let (p, d) = (partial.clone(), done.clone());
            drop(intro.get_sink_info_list(move |r| match r {
                ListResult::Item(i) => {
                    if let Ok(mut p) = p.lock() {
                        p.state.sinks.push(Device {
                            index: i.index,
                            name: i.name.as_deref().unwrap_or("").to_owned(),
                            description: i.description.as_deref().unwrap_or("").to_owned(),
                            volume: to_fraction(i.volume.avg()),
                            mute: i.mute,
                            default: false,
                            monitor: false,
                            channels: i.volume.len(),
                        });
                    }
                }
                ListResult::End => d(false),
                ListResult::Error => d(true),
            }));
            let (p, d) = (partial.clone(), done.clone());
            drop(intro.get_source_info_list(move |r| match r {
                ListResult::Item(i) => {
                    if let Ok(mut p) = p.lock() {
                        p.state.sources.push(Device {
                            index: i.index,
                            name: i.name.as_deref().unwrap_or("").to_owned(),
                            description: i.description.as_deref().unwrap_or("").to_owned(),
                            volume: to_fraction(i.volume.avg()),
                            mute: i.mute,
                            default: false,
                            monitor: i.monitor_of_sink.is_some(),
                            channels: i.volume.len(),
                        });
                    }
                }
                ListResult::End => d(false),
                ListResult::Error => d(true),
            }));
            let (p, d) = (partial.clone(), done.clone());
            drop(intro.get_sink_input_info_list(move |r| match r {
                ListResult::Item(i) => {
                    if let Ok(mut p) = p.lock() {
                        p.state.sink_inputs.push(Stream {
                            index: i.index,
                            name: i.name.as_deref().unwrap_or("").to_owned(),
                            app: i.proplist.get_str("application.name").unwrap_or_default(),
                            icon_name: stream_icon(&i.proplist),
                            device: i.sink,
                            volume: to_fraction(i.volume.avg()),
                            mute: i.mute,
                            channels: i.volume.len(),
                        });
                    }
                }
                ListResult::End => d(false),
                ListResult::Error => d(true),
            }));
            let (p, d) = (partial, done);
            drop(intro.get_source_output_info_list(move |r| match r {
                ListResult::Item(i) => {
                    let app = i.proplist.get_str("application.name").unwrap_or_default();
                    // Peak detectors (pavucontrol, CAVA) are not user streams.
                    if i.proplist.get_str("application.id").as_deref()
                        == Some("org.PulseAudio.pavucontrol")
                    {
                        return;
                    }
                    if let Ok(mut p) = p.lock() {
                        p.state.source_outputs.push(Stream {
                            index: i.index,
                            name: i.name.as_deref().unwrap_or("").to_owned(),
                            app,
                            icon_name: stream_icon(&i.proplist),
                            device: i.source,
                            volume: to_fraction(i.volume.avg()),
                            mute: i.mute,
                            channels: i.volume.len(),
                        });
                    }
                }
                ListResult::End => d(false),
                ListResult::Error => d(true),
            }));
        });
        if issued.is_none() {
            self.refreshing = false;
        }
    }

    fn reply_cb(
        &self,
        reply: Option<Responder>,
        what: &'static str,
    ) -> Option<Box<dyn FnMut(bool) + 'static>> {
        let tx = self.events.clone();
        let mut reply = reply;
        Some(Box::new(move |ok| {
            if let Some(r) = reply.take() {
                let result = if ok {
                    Ok(json!({}))
                } else {
                    Err(ErrorBody::new(
                        ErrorCode::Unavailable,
                        format!("{what} failed"),
                    ))
                };
                let _ = tx.send(AudioEvent::Reply(r, result));
            }
        }))
    }

    fn not_ready() -> ErrorBody {
        ErrorBody::new(ErrorCode::Unavailable, "audio server not connected")
    }

    /// `audio.set`: linear volume 0..1 on every channel.
    pub fn set_volume(
        &mut self,
        target: AudioTarget,
        id: AudioId,
        value: f64,
        reply: Responder,
    ) -> Result<(), (Responder, ErrorBody)> {
        if !self.state.ready {
            return Err((reply, Self::not_ready()));
        }
        let Some((index, channels)) = self.state.resolve(target, id) else {
            return Err((
                reply,
                ErrorBody::new(ErrorCode::Invalid, "no such audio object"),
            ));
        };
        let cv = uniform(channels, value);
        let cb = self.reply_cb(Some(reply), "volume change");
        self.with_context(move |ctx| {
            let mut intro = ctx.introspect();
            drop(match target {
                AudioTarget::Sink => intro.set_sink_volume_by_index(index, &cv, cb),
                AudioTarget::Source => intro.set_source_volume_by_index(index, &cv, cb),
                AudioTarget::SinkInput => intro.set_sink_input_volume(index, &cv, cb),
                AudioTarget::SourceOutput => intro.set_source_output_volume(index, &cv, cb),
            });
        });
        Ok(())
    }

    pub fn set_mute(
        &mut self,
        target: AudioTarget,
        id: AudioId,
        on: bool,
        reply: Responder,
    ) -> Result<(), (Responder, ErrorBody)> {
        if !self.state.ready {
            return Err((reply, Self::not_ready()));
        }
        let Some((index, _)) = self.state.resolve(target, id) else {
            return Err((
                reply,
                ErrorBody::new(ErrorCode::Invalid, "no such audio object"),
            ));
        };
        let cb = self.reply_cb(Some(reply), "mute change");
        self.with_context(move |ctx| {
            let mut intro = ctx.introspect();
            drop(match target {
                AudioTarget::Sink => intro.set_sink_mute_by_index(index, on, cb),
                AudioTarget::Source => intro.set_source_mute_by_index(index, on, cb),
                AudioTarget::SinkInput => intro.set_sink_input_mute(index, on, cb),
                AudioTarget::SourceOutput => intro.set_source_output_mute(index, on, cb),
            });
        });
        Ok(())
    }

    /// `audio.default`: set the default and move every stream to it. The
    /// reply lists the streams that could not be moved.
    pub fn set_default(
        &mut self,
        target: AudioTarget,
        id: AudioId,
        reply: Responder,
    ) -> Result<(), (Responder, ErrorBody)> {
        if !self.state.ready {
            return Err((reply, Self::not_ready()));
        }
        let AudioId::Index(index) = id else {
            return Err((reply, ErrorBody::invalid("audio.default needs an index")));
        };
        let (list, streams) = match target {
            AudioTarget::Sink => (&self.state.sinks, &self.state.sink_inputs),
            AudioTarget::Source => (&self.state.sources, &self.state.source_outputs),
            _ => {
                return Err((
                    reply,
                    ErrorBody::invalid("audio.default only applies to sink or source"),
                ))
            }
        };
        let Some(dev) = list.iter().find(|d| d.index == index) else {
            return Err((reply, ErrorBody::new(ErrorCode::Invalid, "no such device")));
        };
        if target == AudioTarget::Source && dev.monitor {
            return Err((
                reply,
                ErrorBody::invalid("a monitor source cannot be the default input"),
            ));
        }
        let name = dev.name.clone();
        let to_move: Vec<u32> = streams
            .iter()
            .filter(|s| s.device != index)
            .map(|s| s.index)
            .collect();
        let pending = Arc::new(Mutex::new((
            1 + to_move.len(),
            true,
            Vec::<u32>::new(),
            Some(reply),
        )));
        let tx = self.events.clone();
        let finish = move |p: &mut (usize, bool, Vec<u32>, Option<Responder>)| {
            p.0 -= 1;
            if p.0 == 0 {
                if let Some(r) = p.3.take() {
                    let result = if p.1 {
                        Ok(json!({"moved_failed": p.2}))
                    } else {
                        Err(ErrorBody::new(
                            ErrorCode::Unavailable,
                            "could not set the default device",
                        )
                        .with("moved_failed", json!(p.2)))
                    };
                    let _ = tx.send(AudioEvent::Reply(r, result));
                }
            }
        };
        self.with_context(move |ctx| {
            let mut intro = ctx.introspect();
            let set_cb = move |ok: bool| {
                if !ok {
                    if let Ok(mut state) = pending.lock() {
                        state.0 = 1;
                        state.1 = false;
                        finish(&mut state);
                    }
                    return;
                }
                for &stream in &to_move {
                    let (p, f) = (pending.clone(), finish.clone());
                    let cb: Box<dyn FnMut(bool)> = Box::new(move |moved| {
                        if let Ok(mut state) = p.lock() {
                            if !moved {
                                state.2.push(stream);
                            }
                            f(&mut state);
                        }
                    });
                    drop(match target {
                        AudioTarget::Sink => {
                            intro.move_sink_input_by_index(stream, index, Some(cb))
                        }
                        _ => intro.move_source_output_by_index(stream, index, Some(cb)),
                    });
                }
                if let Ok(mut state) = pending.lock() {
                    finish(&mut state);
                }
            };
            drop(match target {
                AudioTarget::Sink => ctx.set_default_sink(&name, set_cb),
                _ => ctx.set_default_source(&name, set_cb),
            });
        });
        Ok(())
    }
}

/// Handle one event from the pulse thread (main thread).
pub fn on_event(app: &mut App, ev: AudioEvent) {
    match ev {
        AudioEvent::State => match app.audio.context_state() {
            Some(State::Ready) => {
                let tx = app.audio.events.clone();
                app.audio.with_context(move |ctx| {
                    let mask = InterestMaskSet::SINK
                        | InterestMaskSet::SOURCE
                        | InterestMaskSet::SINK_INPUT
                        | InterestMaskSet::SOURCE_OUTPUT
                        | InterestMaskSet::SERVER;
                    drop(ctx.subscribe(mask, move |_| {
                        let _ = tx.send(AudioEvent::Changed);
                    }));
                });
            }
            Some(State::Failed) | Some(State::Terminated) => {
                app.audio.teardown();
                app.audio.state = AudioState::default();
                app.publish_audio();
                if app.audio.wanted && app.audio.reconnect.is_none() {
                    let token = app
                        .handle
                        .insert_source(Timer::from_duration(RECONNECT), |_, _, app: &mut App| {
                            app.audio.reconnect = None;
                            if app.audio.wanted {
                                app.audio.start();
                            }
                            TimeoutAction::Drop
                        })
                        .ok();
                    app.audio.reconnect = token;
                }
            }
            _ => {}
        },
        AudioEvent::Changed => {
            if app.audio.running() {
                app.audio.refresh();
            }
        }
        AudioEvent::Snapshot(state) => {
            app.audio.refreshing = false;
            if !app.audio.running() {
                return;
            }
            if *state != app.audio.state {
                app.audio.state = *state;
                app.publish_audio();
            }
            if std::mem::take(&mut app.audio.queued) {
                app.audio.refresh();
            }
        }
        AudioEvent::Reply(r, result) => app.reply_to(r, result),
    }
}

/// Cancel the reconnect timer (shutdown or demand gone).
pub fn cancel_reconnect(app: &mut App) {
    if let Some(t) = app.audio.reconnect.take() {
        app.handle.remove(t);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stream_icon_prefers_icon_name_then_binary() {
        let props = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(a, _)| *a == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            icon_from(props(&[
                ("application.icon_name", "firefox"),
                ("application.process.binary", "firefox-bin")
            ])),
            "firefox"
        );
        assert_eq!(
            icon_from(props(&[("application.process.binary", "mpv")])),
            "mpv"
        );
        assert_eq!(icon_from(props(&[("application.icon_name", "/tmp/x")])), "");
        assert_eq!(icon_from(props(&[])), "");
    }

    use super::*;

    #[test]
    fn volume_fraction_is_clamped() {
        assert_eq!(from_fraction(1.0), Volume::NORMAL);
        assert_eq!(from_fraction(2.0), Volume::NORMAL);
        assert_eq!(from_fraction(-1.0).0, 0);
        assert_eq!(from_fraction(f64::NAN).0, 0);
        assert!((to_fraction(from_fraction(0.42)) - 0.42).abs() < 1e-4);
        assert_eq!(to_fraction(Volume(Volume::NORMAL.0 * 2)), 1.0);
        let cv = uniform(2, 0.5);
        assert_eq!(cv.len(), 2);
    }

    #[test]
    fn resolve_default_and_index() {
        let mut s = AudioState {
            ready: true,
            sinks: vec![
                Device {
                    index: 3,
                    name: "a".into(),
                    channels: 2,
                    ..Device::default()
                },
                Device {
                    index: 7,
                    name: "b".into(),
                    channels: 2,
                    ..Device::default()
                },
            ],
            default_sink: "b".into(),
            sink_inputs: vec![Stream {
                index: 40,
                device: 3,
                channels: 2,
                ..Stream::default()
            }],
            ..AudioState::default()
        };
        s.mark_defaults();
        assert_eq!(s.resolve(AudioTarget::Sink, AudioId::Default), Some((7, 2)));
        assert_eq!(
            s.resolve(AudioTarget::Sink, AudioId::Index(3)),
            Some((3, 2))
        );
        assert_eq!(s.resolve(AudioTarget::SinkInput, AudioId::Default), None);
        assert_eq!(
            s.resolve(AudioTarget::SinkInput, AudioId::Index(40)),
            Some((40, 2))
        );
        assert_eq!(s.default_sink().unwrap().index, 7);
        let j = s.to_json();
        assert_eq!(j["sinks"][1]["default"], true);
        assert!(j["sinks"][0].get("channels").is_none());
    }
}
