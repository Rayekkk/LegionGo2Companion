// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Messages of the bus with random data: neither the fan's guardian nor a macro may fall over one.

use proptest::prelude::*;
use proptest::sample::{Index, select};

use super::*;
use crate::core::testing::random::{cases, damage};

const MANAGER: &str = "org.freedesktop.login1.Manager";
const TROUBLE: &str = "The bus is unavailable.";

/// A message as a program on the bus may write it, in either byte order, with one number and these texts.
pub fn message(
    little: bool,
    kind: u8,
    number: (u8, u32),
    texts: &[(u8, u8, &str)],
    body: &[u8],
) -> Vec<u8> {
    let bytes = |n: u32| match little {
        true => n.to_le_bytes(),
        false => n.to_be_bytes(),
    };
    let mut fields = vec![number.0, 1, b'u', 0];
    fields.extend(bytes(number.1));
    for (code, kind, text) in texts {
        pad(&mut fields, 8);
        fields.extend([*code, 1, *kind, 0]);
        match kind {
            b'g' => fields.push(text.len() as u8),
            _ => fields.extend(bytes(text.len() as u32)),
        }
        fields.extend(text.bytes());
        fields.push(0);
    }
    let mut data = vec![if little { b'l' } else { b'B' }, kind, 0, 1];
    for n in [body.len(), 7, fields.len()] {
        data.extend(bytes(n as u32));
    }
    data.extend(fields);
    pad(&mut data, 8);
    data.extend(body);
    data
}

proptest! {
    #![proptest_config(cases(128))]

    #[test]
    fn our_own_calls_read_back(
        path in "/[a-z0-9/]{0,20}", interface in "[a-z.]{1,20}", member in "[A-Za-z]{1,12}",
        arguments in prop::collection::vec("[^\0]{0,12}", 0..5),
        next in prop::collection::vec(any::<u8>(), 0..20)
    ) {
        let texts = Vec::from_iter(arguments.iter().map(String::as_str));
        let data = method(3, BUS, &path, &interface, &member, &texts);
        // the size is the message's own, whatever follows it in the buffer
        let size = Message::size(&[&data[..], &next].concat());
        prop_assert_eq!(size, Some(data.len()));
        let read = Message::parse(&data, &mut vec![]).unwrap();
        prop_assert_eq!((&read.interface, &read.member), (&interface, &member));
        prop_assert!(read.directed);
        prop_assert_eq!(&read.signature, &"s".repeat(arguments.len()));
        let mut body = Reader::new(&read.body, true);
        for argument in arguments {
            prop_assert_eq!(body.string(), Some(argument));
        }
    }

    #[test]
    fn a_signal_is_read_in_either_byte_order(
        little in any::<bool>(), sender in "[:.a-z0-9]{1,10}", preparing in any::<bool>(),
        reply_to in any::<u32>()
    ) {
        let member = "PrepareForSleep";
        let texts = [(2, b's', MANAGER), (3, b's', member), (7, b's', &*sender), (8, b'g', "b")];
        let body = match little {
            true => u32::from(preparing).to_le_bytes(),
            false => u32::from(preparing).to_be_bytes(),
        };
        let data = message(little, SIGNAL, (5, reply_to), &texts, &body);
        prop_assert_eq!(Message::size(&data), Some(data.len()));
        let read = Message::parse(&data, &mut vec![]).unwrap();
        prop_assert!(read.is_signal(MANAGER, member) && !read.is_signal(BUS, member));
        prop_assert!(!read.directed);
        prop_assert_eq!(read.reader("b").unwrap().u32(), Some(preparing.into()));
        prop_assert!(read.reader("s").is_none(), "not of these types");
        prop_assert_eq!((read.sender, read.reply_to), (sender, reply_to));
    }

    #[test]
    fn a_text_with_a_number_is_read_in_either_byte_order(
        little in any::<bool>(), name in "[a-z_0-9]{0,12}", value in any::<f64>(), then in any::<f64>()
    ) {
        let number = |n: u32| if little { n.to_le_bytes() } else { n.to_be_bytes() };
        let mut body = number(name.len() as u32).to_vec();
        body.extend(name.bytes());
        body.push(0);
        pad(&mut body, 8);
        for value in [value, then] {
            body.extend(if little { value.to_le_bytes() } else { value.to_be_bytes() });
        }
        let mut read = Reader::new(&body, little);
        prop_assert_eq!(read.string(), Some(name));
        prop_assert_eq!(read.f64().map(f64::to_bits), Some(value.to_bits()));
        prop_assert_eq!(read.f64().map(f64::to_bits), Some(then.to_bits()));
        prop_assert_eq!(read.f64(), None, "nothing follows");
    }

    #[test]
    fn a_cut_message_is_waited_for_and_its_head_never_half_read(cut in any::<Index>()) {
        let data = method(3, BUS, BUS_PATH, BUS, "AddMatch", &["type='signal'"]);
        let cut = &data[..16 + cut.index(data.len() - 16)];
        prop_assert_eq!(Message::size(cut), Some(data.len()));
        let body = 4 + "type='signal'".len() + 1;
        if cut.len() < data.len() - body {
            prop_assert!(Message::parse(cut, &mut vec![]).is_none());
        }
    }

    #[test]
    fn a_damaged_message_is_refused_or_holds_only_its_own_bytes(
        damage in damage(), junk in prop::collection::vec(any::<u8>(), 16..80),
        order in select(vec![b'l', b'B', 0])
    ) {
        let good = method(3, BUS, BUS_PATH, BUS, "AddMatch", &["type='signal'"]);
        let mut junk = junk;
        junk[0] = order;
        for data in [damage.of(&good), junk] {
            // the caller has the first 16 bytes before it asks
            if data.len() < 16 {
                continue;
            }
            let size = Message::size(&data);
            let known = matches!(data[0], b'l' | b'B');
            prop_assert!(size.is_none_or(|size| size <= LONGEST && known));
            if let Some(read) = Message::parse(&data, &mut vec![]) {
                prop_assert!(read.body.len() <= data.len() - 16 && read.files.is_empty());
                if let Some(text) = Reader::new(&read.body, read.little).string() {
                    prop_assert!(text.len() <= read.body.len());
                }
            }
        }
    }

    #[test]
    fn a_message_takes_no_more_files_than_came(
        count in prop_oneof![0..6u32, any::<u32>()], here in 0..4usize
    ) {
        let file = |_| OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let mut files = Vec::from_iter((0..here).map(file));
        let data = message(true, METHOD_RETURN, (9, count), &[], &[]);
        let read = Message::parse(&data, &mut files).unwrap();
        prop_assert_eq!(read.files.len(), here.min(count as usize));
        prop_assert_eq!(read.files.len() + files.len(), here);
    }
}

#[test]
fn a_message_has_a_largest_size() {
    let of = |body: u32, fields: u32| {
        let mut data = vec![b'l', SIGNAL, 0, 1];
        for n in [body, 1, fields] {
            data.extend(n.to_le_bytes());
        }
        Message::size(&data)
    };
    let most = 128 * 1024;
    assert_eq!(of(most - 16, 0), Some(most as usize));
    assert_eq!(of(most - 15, 0), None);
    assert_eq!(of(u32::MAX, u32::MAX), None);
}

/// A connection, and the bus at its other end.
fn bus() -> (Bus, UnixStream) {
    let (socket, other) = UnixStream::pair().unwrap();
    let bus = Bus {
        trouble: TROUBLE,
        socket,
        serial: 0,
        buffer: vec![],
        files: vec![],
        waiting: VecDeque::new(),
    };
    (bus, other)
}

/// The bus for one client that only listens to signals: its greeting, `Hello` and the rule it asks for.
pub fn listened_to(listener: &std::os::unix::net::UnixListener) -> (UnixStream, String) {
    let (mut bus, _) = bus();
    bus.socket = listener.accept().unwrap().0;
    let deadline = monotonic() + 10.0;
    bus.expect("\0AUTH EXTERNAL ", deadline).unwrap();
    bus.write(b"OK 0\r\n").unwrap();
    bus.expect("NEGOTIATE_UNIX_FD", deadline).unwrap();
    bus.write(b"AGREE_UNIX_FD\r\n").unwrap();
    bus.expect("BEGIN", deadline).unwrap();
    let mut answer = |serial, member: &str| {
        let call = bus.next(10.0).unwrap().unwrap();
        assert_eq!(call.member, member);
        let done = message(true, METHOD_RETURN, (5, serial), &[], &[]);
        bus.write(&done).unwrap();
        call.reader("s").and_then(|mut body| body.string())
    };
    answer(1, "Hello");
    let rule = answer(2, "AddMatch").unwrap();
    (bus.socket, rule)
}

/// Do this in a thread of its own: it has to end.
#[track_caller]
fn ends<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(work()));
    let limit = std::time::Duration::from_secs(60);
    result.recv_timeout(limit).expect("it waits")
}

#[test]
fn a_silent_bus_is_waited_for_as_long_as_asked() {
    let (mut bus, _other) = bus();
    let began = std::time::Instant::now();
    assert!(bus.next(0.05).unwrap().is_none());
    assert!(began.elapsed() >= Duration::from_millis(50));
}

/// The guardian must look at the fan meanwhile.
#[test]
fn a_bus_that_reads_nothing_is_not_waited_for() {
    let (bus, _other) = bus();
    let sent = ends(move || bus.write(&vec![0; 16 << 20]));
    assert!(sent.is_err(), "only a part was sent");
}

#[test]
fn a_greeting_in_pieces_gets_no_more_time() {
    use std::io::Write;
    let (mut bus, mut other) = bus();
    std::thread::spawn(move || {
        while other.write_all(b"x").is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    let greeted = ends(move || bus.expect("OK ", monotonic() + 0.5));
    assert_eq!(
        greeted,
        Err(Error::os(Some(Errno::ETIMEDOUT as i32), TROUBLE))
    );
}

/// 64 signals may come before the answer of a call; they are kept for later.
#[test]
fn a_call_among_many_signals_is_answered() {
    use std::io::Write;
    for (signals, answered) in [(64, true), (65, false)] {
        let (mut bus, mut other) = bus();
        for _ in 0..signals {
            other
                .write_all(&message(true, SIGNAL, (5, 0), &[], &[]))
                .unwrap();
        }
        let answer = message(true, METHOD_RETURN, (5, 1), &[], &[]);
        other.write_all(&answer).unwrap();
        let called = bus.call(BUS, BUS_PATH, BUS, "Hello", &[]);
        assert_eq!(called.is_ok(), answered, "{signals}");
        assert_eq!(bus.waiting.len(), signals);
    }
}
