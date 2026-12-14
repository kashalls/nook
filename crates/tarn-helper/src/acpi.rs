//! The power button, heard the way Talos hears it: the kernel announces ACPI
//! events, a power button press among them, on the `acpi_event` generic
//! netlink family. So neither logind nor D-Bus is needed to shut down cleanly
//! when someone presses the button or a hypervisor sends an ACPI power-off.

use std::io;

use netlink_sys::Socket;
use netlink_sys::protocols::NETLINK_GENERIC;

const FAMILY: &[u8] = b"acpi_event";
const GROUP: &[u8] = b"acpi_mc_group";
/// The device class the kernel's ACPI button driver gives power buttons.
const POWER_BUTTON: &[u8] = b"button/power";
/// The length of the device class at the start of an ACPI event.
const CLASS_LEN: usize = 20;

const NLMSG_HDRLEN: usize = 16;
const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 1;
const GENL_HDRLEN: usize = 4;
const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_MCAST_GROUPS: u16 = 7;
const CTRL_ATTR_MCAST_GRP_NAME: u16 = 1;
const CTRL_ATTR_MCAST_GRP_ID: u16 = 2;
const ACPI_GENL_ATTR_EVENT: u16 = 1;
/// An attribute's type without its nested and byte-order flags.
const NLA_TYPE_MASK: u16 = 0x3fff;
const BUF_LEN: usize = 8192;

/// A socket that hears the kernel's ACPI events.
pub struct Listener(Socket);

impl Listener {
    /// Joins the kernel's ACPI event group. Fails with `NotFound` on a
    /// machine without ACPI.
    pub fn open() -> io::Result<Self> {
        let mut socket = Socket::new(NETLINK_GENERIC)?;
        socket.bind_auto()?;
        socket.send(&family_request(), 0)?;
        let mut buf = vec![0; BUF_LEN];
        let n = recv(&socket, &mut buf)?;
        socket.add_membership(group_id(&buf[..n])?)?;
        Ok(Self(socket))
    }

    /// Blocks until a power button is pressed.
    pub fn wait(&self) -> io::Result<()> {
        let mut buf = vec![0; BUF_LEN];
        loop {
            let n = recv(&self.0, &mut buf)?;
            if power_button(&buf[..n]) {
                return Ok(());
            }
        }
    }
}

fn recv(socket: &Socket, buf: &mut [u8]) -> io::Result<usize> {
    let len = buf.len();
    let mut free = buf;
    Ok(socket.recv(&mut free, 0)?.min(len))
}

fn align(n: usize) -> usize {
    (n + 3) & !3
}

/// Asks the kernel for the ACPI event family, which names its groups.
fn family_request() -> Vec<u8> {
    let name = [FAMILY, b"\0"].concat();
    let attr_len = 4 + name.len();
    let len = NLMSG_HDRLEN + GENL_HDRLEN + align(attr_len);
    let mut msg = Vec::with_capacity(len);
    msg.extend((len as u32).to_ne_bytes());
    msg.extend(GENL_ID_CTRL.to_ne_bytes());
    msg.extend(NLM_F_REQUEST.to_ne_bytes());
    msg.extend(1u32.to_ne_bytes());
    msg.extend(0u32.to_ne_bytes());
    msg.extend([CTRL_CMD_GETFAMILY, 1, 0, 0]);
    msg.extend((attr_len as u16).to_ne_bytes());
    msg.extend(CTRL_ATTR_FAMILY_NAME.to_ne_bytes());
    msg.extend(name);
    msg.resize(len, 0);
    msg
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The messages in a netlink datagram, as (type, payload).
fn messages(buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut rest = buf;
    std::iter::from_fn(move || {
        let len = u32_at(rest, 0)? as usize;
        let kind = u16_at(rest, 4)?;
        let payload = rest.get(NLMSG_HDRLEN..len)?;
        rest = rest.get(align(len)..).unwrap_or_default();
        Some((kind, payload))
    })
}

/// The attributes in `buf`, as (type, payload).
fn attributes(buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut rest = buf;
    std::iter::from_fn(move || {
        let len = u16_at(rest, 0)? as usize;
        let kind = u16_at(rest, 2)? & NLA_TYPE_MASK;
        let payload = rest.get(4..len)?;
        rest = rest.get(align(len)..).unwrap_or_default();
        Some((kind, payload))
    })
}

/// The generic netlink attributes of a message's payload.
fn genl_attributes(payload: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    attributes(payload.get(GENL_HDRLEN..).unwrap_or_default())
}

fn until_nul(b: &[u8]) -> &[u8] {
    b.split(|&c| c == 0).next().unwrap_or(b)
}

/// The ACPI event group's id, from the kernel's answer to [`family_request`].
fn group_id(buf: &[u8]) -> io::Result<u32> {
    for (kind, payload) in messages(buf) {
        if kind == NLMSG_ERROR {
            let errno = u32_at(payload, 0).map_or(0, |e| e as i32);
            return Err(io::Error::from_raw_os_error(-errno));
        }
        for (kind, groups) in genl_attributes(payload) {
            if kind != CTRL_ATTR_MCAST_GROUPS {
                continue;
            }
            for (_, group) in attributes(groups) {
                let (mut name, mut id) = (None, None);
                for (kind, value) in attributes(group) {
                    match kind {
                        CTRL_ATTR_MCAST_GRP_NAME => name = Some(until_nul(value)),
                        CTRL_ATTR_MCAST_GRP_ID => id = u32_at(value, 0),
                        _ => {}
                    }
                }
                if let (Some(GROUP), Some(id)) = (name, id) {
                    return Ok(id);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "the acpi_event family has no acpi_mc_group",
    ))
}

/// Whether a datagram from the ACPI event group says a power button was pressed.
fn power_button(buf: &[u8]) -> bool {
    messages(buf).any(|(kind, payload)| {
        kind != NLMSG_ERROR
            && genl_attributes(payload).any(|(kind, event)| {
                kind == ACPI_GENL_ATTR_EVENT
                    && event
                        .get(..CLASS_LEN)
                        .is_some_and(|class| until_nul(class) == POWER_BUTTON)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(kind: u16, payload: &[u8]) -> Vec<u8> {
        let len = 4 + payload.len();
        let mut a = [
            &(len as u16).to_ne_bytes()[..],
            &kind.to_ne_bytes(),
            payload,
        ]
        .concat();
        a.resize(align(len), 0);
        a
    }

    fn message(kind: u16, genl: bool, body: &[u8]) -> Vec<u8> {
        let head = if genl { GENL_HDRLEN } else { 0 };
        let len = NLMSG_HDRLEN + head + body.len();
        let mut m = [
            &(len as u32).to_ne_bytes()[..],
            &kind.to_ne_bytes(),
            &[0; 10],
            &vec![0; head],
            body,
        ]
        .concat();
        m.resize(align(len), 0);
        m
    }

    fn group(name: &[u8], id: u32) -> Vec<u8> {
        let nul = [name, b"\0"].concat();
        [
            attr(CTRL_ATTR_MCAST_GRP_NAME, &nul),
            attr(CTRL_ATTR_MCAST_GRP_ID, &id.to_ne_bytes()),
        ]
        .concat()
    }

    fn event(class: &[u8]) -> Vec<u8> {
        let mut e = vec![0; CLASS_LEN + 15 + 8];
        e[..class.len()].copy_from_slice(class);
        message(0x1b, true, &attr(ACPI_GENL_ATTR_EVENT, &e))
    }

    #[test]
    fn the_request_names_the_family() {
        let req = family_request();
        assert_eq!(req.len() % 4, 0);
        assert_eq!(u32_at(&req, 0), Some(req.len() as u32));
        assert_eq!(u16_at(&req, 4), Some(GENL_ID_CTRL));
        assert_eq!(req[NLMSG_HDRLEN], CTRL_CMD_GETFAMILY);
        let attrs: Vec<_> = genl_attributes(&req[NLMSG_HDRLEN..]).collect();
        assert_eq!(attrs, [(CTRL_ATTR_FAMILY_NAME, &b"acpi_event\0"[..])]);
    }

    #[test]
    fn the_event_group_is_found_by_name() {
        let groups = [attr(1, &group(b"other", 9)), attr(2, &group(GROUP, 23))].concat();
        let body = [
            attr(1, &0x1bu16.to_ne_bytes()),
            attr(CTRL_ATTR_MCAST_GROUPS | 0x8000, &groups),
        ]
        .concat();
        assert_eq!(group_id(&message(GENL_ID_CTRL, true, &body)).unwrap(), 23);

        let no_group = message(GENL_ID_CTRL, true, &attr(1, &0x1bu16.to_ne_bytes()));
        assert_eq!(
            group_id(&no_group).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_missing_family_is_the_kernels_error() {
        let err = message(NLMSG_ERROR, false, &(-2i32).to_ne_bytes());
        assert_eq!(group_id(&err).unwrap_err().raw_os_error(), Some(2));
    }

    #[test]
    fn only_the_power_button_counts() {
        assert!(power_button(&event(b"button/power")));
        assert!(power_button(
            &[event(b"ac_adapter"), event(b"button/power")].concat()
        ));
        assert!(!power_button(&event(b"button/sleep")));
        assert!(!power_button(&event(b"button/lid")));
        assert!(!power_button(&event(b"button/powerx")));
        assert!(!power_button(&[]));
    }
}
