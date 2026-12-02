//! Locking and unlocking a smart lock.
//!
//! Which wire a lock takes is decided by its family, as mega-yfue/eufy-sdk
//! (Apache-2.0) decides it in `src/model/capabilities/lock.ts` and
//! `src/model/device-family.ts`:
//!
//! - the Video Smart Lock S330 (device type 55) takes its own `set-payload`
//!   command — **not ported**;
//! - the classic Wi-Fi lock (type 51 with a `T8520` serial whose seventh
//!   character is `2`) takes a per-command ECDH-wrapped "keyed payload" —
//!   **not ported**;
//! - every other lock takes the shared `ff09` frame ([`crate::ff09`]). This
//!   is the path ported here, and the one the Smart Lock C220 / Touch &
//!   Wi-Fi (`T8506`, device type 184) falls to.
//!
//! A device with a P2P id is driven over P2P (the SDK's `routeCommand`):
//! the session goes to the device's station — the device itself when it
//! stands alone — the level-2 key is negotiated (a T8506 offers none: it
//! answers the prompt with a result and takes the envelope as plain JSON,
//! as eufy-security-client sends it), and the frame goes inside
//! a `SET_PAYLOAD` (1350) envelope
//! `{account_id, cmd: 1940, mChannel, mValue3: 0, payload: {apiCommand: 6018,
//! lock_payload, seq_num, time}}`, sent five times 200 ms apart as the SDK
//! sends every unacknowledged P2P control (`sendFf09Actuate` →
//! `sendSetPayloadEnvelope` → `replayLevel2Send`).
//!
//! **Verification.** The SDK verifies the `ff09` frame byte-exact against
//! captures from the T8531 video lock and the T85D0 garage door, and drives
//! lock/unlock over P2P on the T8531. It names no capture from a T8506: that
//! the T8506 takes `ff09` is the SDK's family fall-through, not something
//! it has shown on that hardware. The SDK also treats the P2P actuation as
//! fire-and-forget and reads no reply to it; what this port reads as the
//! acknowledgement (the transport ACK of the sends, a bare int32 result,
//! or a 1940 reply frame) is described on [`Actuation`]. The reply is read
//! as eufy-security-client reads a smart lock's: opened under the key time
//! it carries (not ours), its first byte a signed return code, 0 = done.
//!
//! **Settings travel the same way.** [`Cloud::set_auto_lock`] sends the
//! set-parameter frame (opcode 52, `apiCommand` 6015) through the same
//! session, seal and sends, as eufy-security-client's `setSmartLockParams`
//! sends it to the C220 family; its answer is matched by that opcode.
//!
//! **The C220 family** ([`SMART_LOCK_SERIALS`]) is framed as
//! eufy-security-client frames it — the one public client shown driving a
//! C220 — rather than as the app frames a T8531: PKCS#7 the only padding,
//! and the acting member named by `member.nick_name`.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddrV4, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cloud::{Cloud, Device};
use crate::ff09;
use crate::p2p::{self, Event, Session, codec};

/// Sends of one actuation at most (the SDK's `DIRECT_CMD_SENDS`). The
/// sends stop at the first the lock acknowledges (eufy-security-client
/// sends a command once and retransmits only until it is ACKed): a lock
/// that took the first is not handed four copies to wake its radio for.
const SENDS: usize = 5;
const SEND_SPACING: Duration = Duration::from_millis(200);
/// How long after the last send the lock's answer is waited for (it answers
/// once the bolt has moved, seconds after the command).
const REPLY_WINDOW: Duration = Duration::from_secs(15);
/// The serial prefixes eufy-security-client sends its smart-lock command
/// to (`getSmartLockP2PCommand`: C220 T8506, T8502, T85L0, T85V0, T85P0;
/// its T8510P/T8520P variants are keyed-payload here). It frames them
/// PKCS#7-only and names the acting member by `member.nick_name`.
const SMART_LOCK_SERIALS: &[&str] = &["T8506", "T8502", "T85L0", "T85V0", "T85P0"];

/// The eufy device types of locks and safes (the SDK's `LOCK_TYPES`).
const LOCK_TYPES: &[i64] = &[
    50, 51, 52, 53, 54, 55, 56, 57, 58, 140, 141, 142, 143, 180, 184, 189, 201, 202, 209,
];
/// The Video Smart Lock S330.
const VIDEO_SMART_LOCK: i64 = 55;
/// The Wi-Fi smart lock type, shared by the classic unit and later ones.
const LOCK_WIFI: i64 = 51;

/// The wire a lock's actuation takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// The shared `ff09` frame (ported).
    Ff09,
    /// The video lock's own `set-payload` (not ported).
    VideoLockPayload,
    /// The classic Wi-Fi lock's keyed payload (not ported).
    KeyedPayload,
}

/// The wire `device` takes, or why it cannot be locked here.
pub fn lock_wire(device: &Device) -> Result<Wire, String> {
    if !LOCK_TYPES.contains(&device.device_type) {
        return Err(format!("device type {} is not a lock", device.device_type));
    }
    if device.device_type == VIDEO_SMART_LOCK {
        return Ok(Wire::VideoLockPayload);
    }
    let serial = device.serial.as_bytes();
    if device.device_type == LOCK_WIFI
        && device.serial.starts_with("T8520")
        && serial.get(6) == Some(&b'2')
    {
        return Ok(Wire::KeyedPayload);
    }
    Ok(Wire::Ff09)
}

fn smart_lock(device: &Device) -> bool {
    SMART_LOCK_SERIALS
        .iter()
        .any(|prefix| device.serial.starts_with(prefix))
}

/// How a lock's `ff09` plaintext is padded: PKCS#7-only for the families
/// eufy-security-client drives ([`SMART_LOCK_SERIALS`]), else as the app
/// captures show.
pub fn padding_of(device: &Device) -> ff09::Padding {
    if smart_lock(device) {
        ff09::Padding::Pkcs7Only
    } else {
        ff09::Padding::AppZeroPad
    }
}

fn text<'a>(raw: &'a Value, pointer: &str) -> Option<&'a str> {
    raw.pointer(pointer)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// The station a device's traffic goes through: `parent_sn` when it names
/// another device, else `station_sn`, else the device itself.
pub fn station_of(device: &Device) -> String {
    text(&device.raw, "/parent_sn")
        .filter(|parent| *parent != device.serial)
        .or_else(|| text(&device.raw, "/station_sn"))
        .unwrap_or(&device.serial)
        .to_string()
}

/// The lock's channel on its station (`device_channel`, 0 when a
/// stand-alone device states none). An attached device must state one.
pub fn channel_of(device: &Device, standalone: bool) -> Result<u8, String> {
    match device.raw.get("device_channel").and_then(Value::as_u64) {
        Some(channel) => {
            u8::try_from(channel).map_err(|_| format!("device_channel {channel} out of range"))
        }
        None if standalone => Ok(0),
        None => Err(format!(
            "{} states no channel on its station",
            device.serial
        )),
    }
}

/// Who the frame says acts: the lock's `member.admin_user_id` and
/// `member.short_user_id`, and — for the families eufy-security-client
/// drives ([`SMART_LOCK_SERIALS`]) — the record's `member.nick_name`, as
/// that client names it; otherwise the account's acting name — or, when the
/// account names none (a session kept before sessions carried it), the
/// member the lock's own record names: its `member.email` local part (what
/// a sign-in would name it), else its `member.nick_name` (the name the SDK's
/// keyed-payload path shows the acting member by).
pub fn identity_of(device: &Device, acting_name: &str) -> Result<ff09::Identity, String> {
    let admin = text(&device.raw, "/member/admin_user_id")
        .ok_or("the lock's record names no member.admin_user_id")?;
    let short = text(&device.raw, "/member/short_user_id")
        .ok_or("the lock's record names no member.short_user_id")?;
    let named = |pointer: &str| {
        text(&device.raw, pointer)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let nick = smart_lock(device)
        .then(|| named("/member/nick_name"))
        .flatten()
        .map(str::to_string);
    let acting_name = nick
        .or_else(|| Some(acting_name.trim().to_string()).filter(|name| !name.is_empty()))
        .or_else(|| named("/member/email").map(crate::cloud::local_part))
        .or_else(|| named("/member/nick_name").map(str::to_string))
        .ok_or("no acting name: the session names no account and the lock's record names no member; sign in to eufy again")?;
    Ok(ff09::Identity {
        admin_user_id: admin.to_string(),
        user_name: acting_name,
        short_user_id: short.to_string(),
        device_serial: device.serial.clone(),
    })
}

fn private_ipv4(text: &str) -> Option<Ipv4Addr> {
    let ip: Ipv4Addr = text.trim().parse().ok()?;
    ip.is_private().then_some(ip)
}

/// The freshest private IPv4 among a record's parameter values, else its
/// `local_ip` or `ip_addr` (the SDK's `freshestLanIp`).
pub fn lan_address(raw: &Value) -> Option<Ipv4Addr> {
    let from_params = raw
        .get("params")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|param| {
            let ip = private_ipv4(param.get("param_value")?.as_str()?)?;
            Some((
                param
                    .get("update_time")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                ip,
            ))
        })
        .max_by_key(|(time, _)| *time)
        .map(|(_, ip)| ip);
    from_params.or_else(|| {
        ["local_ip", "ip_addr"]
            .iter()
            .find_map(|key| private_ipv4(raw.get(key)?.as_str()?))
    })
}

/// The lookup servers a record's `p2p_conn` (else `app_conn`) names,
/// resolved to IPv4.
pub fn lookup_servers(raw: &Value) -> Vec<SocketAddrV4> {
    let Some(conn) = text(raw, "/p2p_conn").or_else(|| text(raw, "/app_conn")) else {
        return Vec::new();
    };
    codec::decode_cloud_hosts(conn)
        .iter()
        .filter_map(|host| {
            (host.as_str(), codec::CLOUD_LOOKUP_PORT)
                .to_socket_addrs()
                .ok()?
                .find_map(|addr| match addr {
                    std::net::SocketAddr::V4(v4) => Some(v4),
                    _ => None,
                })
        })
        .collect()
}

/// The `SET_PAYLOAD` command fields for one frame: `cmd` 1940, `mValue3` 0,
/// and the `TRANSFER_PAYLOAD` payload.
pub fn transfer_command(frame: &ff09::Frame) -> (u32, Value, u32) {
    (ff09::CMD_TRANSFER_PAYLOAD, frame.transfer_payload(), 0)
}

/// What came back from an actuation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Actuation {
    /// How many of the sends the device acknowledged at the transport
    /// level (PPCS ACK of the DATA packet) — delivery, not execution.
    pub acknowledged_sends: usize,
    /// A bare int32 result the device answered on the lock's channel, if
    /// any (the SDK reads negative values as refusals: -104, -108, …).
    pub result_code: Option<i32>,
    /// The lock's own answer: a 1940 `ON_OFF_LOCK` frame, opened under the
    /// key time it carries. Its status byte, signed, is 0 when the lock
    /// did it (eufy-security-client's reading); any other is a refusal.
    pub reply: Option<ff09::Reply>,
    /// How the command was sealed ([`p2p::Seal::None`] when not recorded).
    pub seal: p2p::Seal,
    /// Where the time went, from the start of the command.
    pub timings: Timings,
}

/// When each part of a command finished, in milliseconds from its start
/// (`None`: not reached, or not recorded). What a slow command is read by:
/// the cloud's DSK key, the P2P connection, the key exchange, the first
/// send the lock acknowledged, and the lock's own answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timings {
    pub dsk_ms: Option<u64>,
    pub connected_ms: Option<u64>,
    pub keyed_ms: Option<u64>,
    pub delivered_ms: Option<u64>,
    pub answered_ms: Option<u64>,
}

impl std::fmt::Display for Timings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts = [
            ("key", self.dsk_ms),
            ("connected", self.connected_ms),
            ("keyed", self.keyed_ms),
            ("delivered", self.delivered_ms),
            ("answered", self.answered_ms),
        ];
        let mut first = true;
        for (name, at) in parts {
            if let Some(at) = at {
                write!(
                    f,
                    "{}{name} {:.1}s",
                    if first { "" } else { ", " },
                    at as f64 / 1000.0
                )?;
                first = false;
            }
        }
        Ok(())
    }
}

impl std::fmt::Display for Actuation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} sends acknowledged", self.acknowledged_sends)?;
        if self.seal != p2p::Seal::None {
            write!(f, " {}", self.seal)?;
        }
        if let Some(code) = self.result_code {
            write!(f, ", result {code}")?;
        }
        match &self.reply {
            Some(reply) => write!(f, ", the lock answered {}", reply.status as i8),
            None if self.result_code.is_none() => write!(f, ", no answer"),
            None => write!(f, ", no answer from the lock itself"),
        }?;
        if self.timings != Timings::default() {
            write!(f, " ({})", self.timings)?;
        }
        Ok(())
    }
}

/// A lock's answer frame as it arrived: the frame (hex), the key time its
/// envelope carries, and the serial it names.
#[derive(Debug, Clone)]
struct LockAnswer {
    payload: String,
    time: u32,
    serial: Option<String>,
}

/// Folds the session's events into what an actuation learned.
#[derive(Debug)]
pub struct Replies {
    /// The opcode the lock's answer frame carries: the command's own.
    opcode: u16,
    sent: BTreeSet<u16>,
    acked: BTreeSet<u16>,
    result: Option<i32>,
    answer: Option<LockAnswer>,
    /// When the first send was acknowledged, and the lock answered.
    delivered_at: Option<Instant>,
    answered_at: Option<Instant>,
}

impl Default for Replies {
    /// The replies to a lock or unlock.
    fn default() -> Self {
        Self::answering(ff09::OPCODE_ON_OFF_LOCK)
    }
}

impl Replies {
    /// The replies to a command whose answer frame carries `opcode`.
    pub fn answering(opcode: u16) -> Self {
        Self {
            opcode,
            sent: BTreeSet::new(),
            acked: BTreeSet::new(),
            result: None,
            answer: None,
            delivered_at: None,
            answered_at: None,
        }
    }

    /// Note that a send went out under DATA sequence number `seq`.
    pub fn sent(&mut self, seq: u16) {
        self.sent.insert(seq);
    }

    /// Take one event: an ACK of one of our sends, a bare result on
    /// `channel` (a negative one is kept over a non-negative one), or the
    /// lock's answer, `{cmd: 1940, payload: {lock_payload, time, dev_sn}}`
    /// carrying an `ON_OFF_LOCK` frame. The lock answers under a key time of
    /// its own (eufy-security-client opens it with the reply's `time`);
    /// one under ours is preferred.
    pub fn note(&mut self, event: &Event, channel: u8, key_time: u32) {
        match event {
            Event::Acked(seq) if self.sent.contains(seq) => {
                self.acked.insert(*seq);
                self.delivered_at.get_or_insert_with(Instant::now);
            }
            Event::CommandResult { code, channel: on } if *on == channel => {
                if self.result.is_none_or(|kept| kept >= 0) {
                    self.result = Some(*code);
                }
            }
            Event::Json { json, .. } if json.get("cmd").and_then(Value::as_u64) == Some(1940) => {
                let payload = &json["payload"];
                let time = payload.get("time").and_then(ff09::reply_key_time);
                let Some(lock_payload) = payload.get("lock_payload").and_then(Value::as_str) else {
                    return;
                };
                let lock_answer = ff09::frame_opcode(lock_payload)
                    .is_some_and(|(opcode, _)| opcode == self.opcode);
                let kept_is_ours = self.answer.as_ref().is_some_and(|a| a.time == key_time);
                if let Some(time) = time
                    && lock_answer
                    && !kept_is_ours
                {
                    self.answered_at.get_or_insert_with(Instant::now);
                    self.answer = Some(LockAnswer {
                        payload: lock_payload.to_string(),
                        time,
                        serial: payload
                            .get("dev_sn")
                            .and_then(Value::as_str)
                            .filter(|sn| !sn.is_empty())
                            .map(str::to_string),
                    });
                }
            }
            _ => {}
        }
    }

    /// Whether a send has been acknowledged, so no more are sent.
    pub fn delivered(&self) -> bool {
        !self.acked.is_empty()
    }

    /// Whether nothing more is worth waiting for: a send was delivered and
    /// the lock answered, or the device refused it outright.
    pub fn settled(&self) -> bool {
        !self.acked.is_empty()
            && (self.answer.is_some() || self.result.is_some_and(|code| code < 0))
    }

    /// The outcome: a refusal or no delivery is an error.
    pub fn finish(self, who: &ff09::Identity) -> Result<Actuation, String> {
        if let Some(code) = self.result.filter(|code| *code < 0) {
            return Err(format!("the lock refused the command (result {code})"));
        }
        if self.acked.is_empty() {
            return Err(format!(
                "the lock acknowledged none of the {} sends",
                self.sent.len()
            ));
        }
        let reply = match &self.answer {
            Some(answer) => Some(ff09::parse_reply(&ff09::decrypt_frame(
                &answer.payload,
                answer.time,
                &who.admin_user_id,
                answer.serial.as_deref().unwrap_or(&who.device_serial),
            )?)?),
            None => None,
        };
        if let Some(status) = reply.as_ref().map(|reply| reply.status as i8)
            && status != 0
        {
            return Err(format!(
                "the lock refused the command (its answer says {status})"
            ));
        }
        Ok(Actuation {
            acknowledged_sends: self.acked.len(),
            result_code: self.result,
            reply,
            seal: p2p::Seal::None,
            timings: Timings::default(),
        })
    }
}

/// What a command asks of a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// Lock (`true`) or unlock.
    Lock(bool),
    /// Set its auto-lock.
    AutoLock(ff09::AutoLock),
}

impl Order {
    fn frame(&self, who: &ff09::Identity, padding: ff09::Padding) -> Result<ff09::Frame, String> {
        match self {
            Self::Lock(locked) => ff09::lock_frame_now(*locked, who, padding),
            Self::AutoLock(setting) => ff09::auto_lock_frame_now(setting, who, padding),
        }
    }

    fn opcode(&self) -> u16 {
        match self {
            Self::Lock(_) => ff09::OPCODE_ON_OFF_LOCK,
            Self::AutoLock(_) => ff09::OPCODE_SET_LOCK_PARAM,
        }
    }
}

impl Cloud {
    /// Set a smart lock's auto-lock over P2P: the same session, seal and
    /// sends as [`Cloud::set_locked`], carrying the set-parameter frame
    /// ([`ff09::auto_lock_frame`]) instead. Build `setting` from what the lock
    /// last reported ([`Device::auto_lock`]) with only the part meant to
    /// change changed: the lock takes all five fields at once.
    ///
    /// **Not yet seen working on a lock**: eufy-security-client sends this
    /// exact frame (`setSmartLockParams`), but no command here has set a
    /// parameter on real hardware.
    pub fn set_auto_lock(
        &mut self,
        device: &Device,
        setting: ff09::AutoLock,
    ) -> Result<Actuation, String> {
        self.order(device, Order::AutoLock(setting))
    }

    /// Lock (`true`) or unlock (`false`) a smart lock over P2P.
    ///
    /// Answers once the device has acknowledged delivery of the command;
    /// refuses a lock family whose wire is not ported, a device without a
    /// P2P id, and a device that answers with a negative result. Blocks for
    /// up to about a minute and a half (connect, key, sends, replies).
    pub fn set_locked(&mut self, device: &Device, locked: bool) -> Result<Actuation, String> {
        self.order(device, Order::Lock(locked))
    }

    fn order(&mut self, device: &Device, order: Order) -> Result<Actuation, String> {
        match lock_wire(device)? {
            Wire::Ff09 => {}
            Wire::VideoLockPayload => {
                return Err("the video smart lock's own command is not ported".into());
            }
            Wire::KeyedPayload => {
                return Err("the classic Wi-Fi lock's keyed command is not ported".into());
            }
        }
        if device.p2p_did.is_none() {
            return Err(format!(
                "{} has no P2P id; its lock command goes over the cloud's MQTT broker, which is not ported",
                device.serial
            ));
        }
        let who = identity_of(device, &self.acting_name())?;
        let station_serial = station_of(device);
        let standalone = station_serial == device.serial;
        let station = if standalone {
            device.clone()
        } else {
            self.devices()?
                .into_iter()
                .find(|candidate| candidate.serial == station_serial)
                .ok_or_else(|| format!("station {station_serial} is not in the device list"))?
        };
        let channel = channel_of(device, standalone)?;
        let p2p_did = station
            .p2p_did
            .clone()
            .ok_or_else(|| format!("station {station_serial} has no P2P id"))?;
        let account_id = text(&station.raw, "/member/admin_user_id")
            .map(str::to_string)
            .or_else(|| self.user_id().map(str::to_string))
            .ok_or("not signed in")?;
        let started = Instant::now();
        let since = move || Some(started.elapsed().as_millis() as u64);
        let dsk_key = self.dsk_key(&station_serial).ok();
        let mut timings = Timings {
            dsk_ms: since(),
            ..Timings::default()
        };
        let config = p2p::Config {
            serial: station_serial.clone(),
            p2p_did,
            lookup_servers: lookup_servers(&station.raw),
            dsk_key,
            local_address: lan_address(&station.raw),
            broadcast: true,
        };
        let mut session = match Session::connect(config) {
            Ok(session) => session,
            Err(error) => {
                // A stale DSK key could be why; the next command asks afresh.
                self.forget_dsk_key(&station_serial);
                return Err(format!("{error} (after {timings})"));
            }
        };
        timings.connected_ms = since();
        let result = self.actuate(
            &mut session,
            &who,
            &account_id,
            (&station_serial, channel),
            (order, padding_of(device)),
            (started, timings),
        );
        session.close();
        result
    }

    fn actuate(
        &mut self,
        session: &mut Session,
        who: &ff09::Identity,
        account_id: &str,
        (station_serial, channel): (&str, u8),
        (order, padding): (Order, ff09::Padding),
        (started, mut timings): (Instant, Timings),
    ) -> Result<Actuation, String> {
        let since = |at: Instant| Some(at.saturating_duration_since(started).as_millis() as u64);
        let cipher_user = account_id.to_string();
        session
            .establish_level2(
                &mut |cipher_id| self.cipher_keys(cipher_id, &cipher_user, station_serial),
                p2p::session::LEVEL2_GRACE,
            )
            .map_err(|error| format!("{error} (after {timings})"))?;
        timings.keyed_ms = since(Instant::now());
        let frame = order.frame(who, padding)?;
        let (cmd, payload, m_value3) = transfer_command(&frame);
        let mut replies = Replies::answering(order.opcode());
        let drain = |session: &mut Session, replies: &mut Replies| {
            while let Some(event) = session.next_event() {
                replies.note(&event, channel, frame.time);
            }
        };
        for _ in 0..SENDS {
            replies
                .sent(session.send_control_level2(cmd, channel, account_id, &payload, m_value3)?);
            // Pumped until acknowledged or the spacing is up, whichever is
            // first: the ACK of a lock nearby arrives in milliseconds.
            let next = Instant::now() + SEND_SPACING;
            while Instant::now() < next && !replies.delivered() {
                session.pump(Instant::now() + Duration::from_millis(20))?;
                drain(session, &mut replies);
            }
            if replies.delivered() {
                break;
            }
        }
        let deadline = Instant::now() + REPLY_WINDOW;
        while Instant::now() < deadline && !replies.settled() {
            session.pump(Instant::now() + Duration::from_millis(100))?;
            drain(session, &mut replies);
        }
        let seal = session.seal();
        timings.delivered_ms = replies.delivered_at.and_then(since);
        timings.answered_ms = replies.answered_at.and_then(since);
        replies
            .finish(who)
            .map(|actuation| Actuation {
                seal,
                timings,
                ..actuation
            })
            .map_err(|error| format!("{error} (sent {seal}; {timings})"))
    }
}

/// The plaintext of the `SET_PAYLOAD` envelope a lock command carries,
/// before sealing (what [`Session::send_control_level2`] seals).
pub fn envelope(account_id: &str, channel: u8, frame: &ff09::Frame) -> Value {
    let (cmd, payload, m_value3) = transfer_command(frame);
    json!({"account_id": account_id, "cmd": cmd, "mChannel": channel, "mValue3": m_value3, "payload": payload})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::device_of;

    /// A synthetic stand-alone lock record shaped like a cloud listing.
    fn lock_record() -> Value {
        json!({
            "device_sn": "T8506P0000000000",
            "device_name": "Lock",
            "device_type": 184,
            "device_model": "T8506",
            "station_sn": "T8506P0000000000",
            "p2p_did": "XXXXXXX-000000-XXXXX",
            "member": {"admin_user_id": "0".repeat(40), "short_user_id": "0003"},
            "params": [
                {"param_type": 1176, "param_value": "192.168.0.20", "update_time": 10},
                {"param_type": 1177, "param_value": "10.0.0.9", "update_time": 20},
                {"param_type": 6000, "param_value": "4"}
            ]
        })
    }

    fn device(raw: Value) -> Device {
        device_of(&raw).unwrap()
    }

    #[test]
    fn the_t8506_takes_the_ff09_frame() {
        assert_eq!(lock_wire(&device(lock_record())), Ok(Wire::Ff09));
    }

    #[test]
    fn other_lock_families_take_the_wires_not_ported() {
        let mut raw = lock_record();
        raw["device_type"] = json!(55);
        assert_eq!(lock_wire(&device(raw)), Ok(Wire::VideoLockPayload));
        let mut raw = lock_record();
        raw["device_type"] = json!(51);
        raw["device_sn"] = json!("T8520P2000000000");
        assert_eq!(lock_wire(&device(raw.clone())), Ok(Wire::KeyedPayload));
        raw["device_sn"] = json!("T8520P1000000000");
        assert_eq!(lock_wire(&device(raw)), Ok(Wire::Ff09));
        let mut raw = lock_record();
        raw["device_type"] = json!(8);
        assert!(lock_wire(&device(raw)).is_err());
    }

    #[test]
    fn the_identity_comes_from_the_member_and_the_acting_name() {
        let who = identity_of(&device(lock_record()), "someone").unwrap();
        assert_eq!(who.admin_user_id, "0".repeat(40));
        assert_eq!(who.short_user_id, "0003");
        assert_eq!(who.user_name, "someone");
        assert_eq!(who.device_serial, "T8506P0000000000");
        assert!(identity_of(&device(lock_record()), "").is_err());
        let mut raw = lock_record();
        raw["member"] = json!({"admin_user_id": "0".repeat(40)});
        assert!(
            identity_of(&device(raw), "someone")
                .unwrap_err()
                .contains("short_user_id")
        );
    }

    #[test]
    fn with_no_acting_name_the_lock_record_names_the_member() {
        let mut raw = lock_record();
        raw["device_sn"] = json!("T8531P0000000000");
        raw["member"]["nick_name"] = json!("Member");
        raw["member"]["email"] = json!("member@example.com");
        // The account's own name wins over the record's.
        assert_eq!(
            identity_of(&device(raw.clone()), "someone")
                .unwrap()
                .user_name,
            "someone"
        );
        // With none, the member's email local part, as the sign-in would name it.
        assert_eq!(
            identity_of(&device(raw.clone()), "").unwrap().user_name,
            "member"
        );
        // Then the member's display name.
        raw["member"]["email"] = json!("");
        assert_eq!(
            identity_of(&device(raw.clone()), " ").unwrap().user_name,
            "Member"
        );
        // A record that names nobody still refuses.
        raw["member"]["nick_name"] = json!("");
        assert!(
            identity_of(&device(raw), "")
                .unwrap_err()
                .contains("acting name")
        );
    }

    #[test]
    fn topology_and_channel() {
        let lock = device(lock_record());
        assert_eq!(station_of(&lock), "T8506P0000000000");
        assert_eq!(channel_of(&lock, true), Ok(0));
        let mut raw = lock_record();
        raw["parent_sn"] = json!("T8010P0000000000");
        raw["station_sn"] = json!("");
        let attached = device(raw.clone());
        assert_eq!(station_of(&attached), "T8010P0000000000");
        assert!(channel_of(&attached, false).is_err());
        raw["device_channel"] = json!(3);
        assert_eq!(channel_of(&device(raw), false), Ok(3));
        let mut raw = lock_record();
        raw["parent_sn"] = json!("T8506P0000000000");
        assert_eq!(station_of(&device(raw)), "T8506P0000000000");
    }

    #[test]
    fn the_lan_address_is_the_freshest_private_one() {
        assert_eq!(
            lan_address(&lock_record()),
            Some(Ipv4Addr::new(10, 0, 0, 9))
        );
        assert_eq!(
            lan_address(&json!({"ip_addr": "192.168.1.4"})),
            Some(Ipv4Addr::new(192, 168, 1, 4))
        );
        assert_eq!(lan_address(&json!({"ip_addr": "203.0.113.4"})), None);
    }

    #[test]
    fn the_envelope_is_the_transfer_payload_in_a_set_payload() {
        let who = identity_of(&device(lock_record()), "someone").unwrap();
        let frame = ff09::lock_frame(true, &who, 1_700_000_000, 7, 1_700_000_000).unwrap();
        let value = envelope("acct", 0, &frame);
        assert_eq!(value["cmd"], 1940);
        assert_eq!(value["mChannel"], 0);
        assert_eq!(value["mValue3"], 0);
        assert_eq!(value["payload"]["apiCommand"], 6018);
        assert_eq!(value["payload"]["time"], 1_700_000_007);
        assert_eq!(value["payload"]["seq_num"], 1_700_000_000);
        assert_eq!(
            value["payload"]["lock_payload"],
            frame.lock_payload.as_str()
        );
    }

    fn who() -> ff09::Identity {
        identity_of(&device(lock_record()), "someone").unwrap()
    }

    #[test]
    fn delivery_with_no_answer_is_a_success_with_nothing_more() {
        let mut replies = Replies::default();
        replies.sent(4);
        replies.sent(5);
        assert!(!replies.delivered(), "nothing acknowledged yet: send again");
        replies.note(&Event::Acked(77), 0, 9);
        assert!(
            !replies.delivered(),
            "an ACK of somebody else's packet is not ours"
        );
        replies.note(&Event::Acked(5), 0, 9);
        assert!(replies.delivered(), "one ACK: no more sends");
        assert!(!replies.settled());
        let outcome = replies.finish(&who()).unwrap();
        assert_eq!(
            outcome,
            Actuation {
                acknowledged_sends: 1,
                result_code: None,
                reply: None,
                seal: p2p::Seal::None,
                timings: Timings::default(),
            }
        );
    }

    #[test]
    fn no_delivery_is_an_error() {
        let mut replies = Replies::default();
        replies.sent(4);
        replies.note(&Event::Acked(3), 0, 9);
        assert!(
            replies
                .finish(&who())
                .unwrap_err()
                .contains("none of the 1 sends")
        );
    }

    #[test]
    fn a_negative_result_on_the_lock_channel_is_a_refusal() {
        let mut replies = Replies::default();
        replies.sent(1);
        replies.note(&Event::Acked(1), 0, 9);
        replies.note(
            &Event::CommandResult {
                code: -5,
                channel: 3,
            },
            0,
            9,
        );
        replies.note(
            &Event::CommandResult {
                code: 0,
                channel: 0,
            },
            0,
            9,
        );
        replies.note(
            &Event::CommandResult {
                code: -108,
                channel: 0,
            },
            0,
            9,
        );
        replies.note(
            &Event::CommandResult {
                code: 0,
                channel: 0,
            },
            0,
            9,
        );
        assert!(replies.settled());
        assert!(replies.finish(&who()).unwrap_err().contains("-108"));
    }

    /// eufy-security-client names the acting member of a C220 by the
    /// lock record's `member.nick_name`, and frames it PKCS#7-only.
    #[test]
    fn a_c220_is_framed_as_eufy_security_client_frames_it() {
        let mut raw = lock_record();
        raw["member"]["nick_name"] = json!("Member");
        let lock = device(raw.clone());
        assert_eq!(identity_of(&lock, "someone").unwrap().user_name, "Member");
        assert_eq!(padding_of(&lock), ff09::Padding::Pkcs7Only);
        raw["member"]["nick_name"] = json!("");
        assert_eq!(
            identity_of(&device(raw), "someone").unwrap().user_name,
            "someone"
        );
        let mut raw = lock_record();
        raw["device_sn"] = json!("T8531P0000000000");
        raw["member"]["nick_name"] = json!("Member");
        let video = device(raw);
        assert_eq!(identity_of(&video, "someone").unwrap().user_name, "someone");
        assert_eq!(padding_of(&video), ff09::Padding::AppZeroPad);
    }

    /// The lock's answer to a lock/unlock: an ff09 frame of the same
    /// opcode under its own key time, the plaintext a signed status byte
    /// (0 = done, as eufy-security-client reads it) then fields.
    fn lock_reply(who: &ff09::Identity, status: i8, time: u32) -> Value {
        let payload = ff09::test_reply_frame(
            ff09::OPCODE_ON_OFF_LOCK,
            &[status as u8, 0xa1, 0x01, 0x00],
            &who.admin_user_id,
            &who.device_serial,
            time,
        );
        json!({"cmd": 1940, "payload": {"dev_sn": who.device_serial, "lock_payload": payload, "time": format!("{time:x}")}})
    }

    fn notify(json: Value) -> Event {
        Event::Json {
            command: 1351,
            channel: 0,
            json,
        }
    }

    /// The lock answers under a key time of its own, never ours; the reply
    /// is opened with the time it carries.
    #[test]
    fn a_reply_under_the_locks_own_time_is_read() {
        let who = who();
        let ours = 0x6a00_0021;
        let mut replies = Replies::default();
        replies.sent(1);
        replies.note(&Event::Acked(1), 0, ours);
        replies.note(
            &Event::CommandResult {
                code: 0,
                channel: 0,
            },
            0,
            ours,
        );
        // The bare result says it was received; the lock's own answer is
        // still worth waiting for.
        assert!(!replies.settled());
        replies.note(
            &notify(json!({"cmd": 1940, "payload": {"lock_payload": "ff09", "time": "1"}})),
            0,
            ours,
        );
        assert!(!replies.settled());
        replies.note(&notify(lock_reply(&who, 0, 0x6a00_0f40)), 0, ours);
        assert!(replies.settled());
        let outcome = replies.finish(&who).unwrap();
        assert_eq!(outcome.reply.unwrap().status, 0);
        assert_eq!(outcome.result_code, Some(0));
    }

    /// An auto-lock command is answered under its own opcode: the lock's
    /// answer to a lock command (a late one, say) is not its answer.
    #[test]
    fn a_setting_is_answered_under_its_own_opcode() {
        let who = who();
        let mut replies = Replies::answering(ff09::OPCODE_SET_LOCK_PARAM);
        replies.sent(1);
        replies.note(&Event::Acked(1), 0, 5);
        replies.note(&notify(lock_reply(&who, 0, 0x6a00_0f40)), 0, 5);
        assert!(
            !replies.settled(),
            "a lock answer does not settle a setting"
        );
        let payload = ff09::test_reply_frame(
            ff09::OPCODE_SET_LOCK_PARAM,
            &[0, 0xa1, 0x01, 0x00],
            &who.admin_user_id,
            &who.device_serial,
            0x6a00_0f41,
        );
        replies.note(
            &notify(json!({"cmd": 1940, "payload": {"lock_payload": payload, "time": "6a000f41"}})),
            0,
            5,
        );
        assert!(replies.settled());
        assert_eq!(replies.finish(&who).unwrap().reply.unwrap().status, 0);
    }

    /// A reply whose status is not 0 is the lock saying no.
    #[test]
    fn a_reply_with_a_nonzero_status_is_a_refusal() {
        let who = who();
        let mut replies = Replies::default();
        replies.sent(1);
        replies.note(&Event::Acked(1), 0, 5);
        replies.note(&notify(lock_reply(&who, -3, 0x6a00_0f40)), 0, 5);
        assert!(replies.settled());
        let error = replies.finish(&who).unwrap_err();
        assert!(error.contains("-3"), "{error}");
    }

    #[test]
    fn an_actuation_says_what_the_lock_answered() {
        let none = Actuation {
            acknowledged_sends: 5,
            result_code: None,
            reply: None,
            seal: p2p::Seal::None,
            timings: Timings::default(),
        };
        assert_eq!(none.to_string(), "5 sends acknowledged, no answer");
        let clear = Actuation {
            seal: p2p::Seal::Clear,
            ..none.clone()
        };
        assert_eq!(
            clear.to_string(),
            "5 sends acknowledged in the clear, no answer"
        );
        let answered = Actuation {
            acknowledged_sends: 2,
            result_code: Some(0),
            reply: Some(ff09::Reply {
                status: 0,
                fields: vec![],
            }),
            seal: p2p::Seal::None,
            timings: Timings::default(),
        };
        assert_eq!(
            answered.to_string(),
            "2 sends acknowledged, result 0, the lock answered 0"
        );
        // Where the time went, so a slow command says which part was slow.
        let timed = Actuation {
            acknowledged_sends: 1,
            seal: p2p::Seal::Clear,
            timings: Timings {
                dsk_ms: Some(0),
                connected_ms: Some(1_240),
                keyed_ms: Some(1_480),
                delivered_ms: Some(1_530),
                answered_ms: None,
            },
            ..answered.clone()
        };
        assert_eq!(
            timed.to_string(),
            "1 sends acknowledged in the clear, result 0, the lock answered 0 \
             (key 0.0s, connected 1.2s, keyed 1.5s, delivered 1.5s)"
        );
    }
}
