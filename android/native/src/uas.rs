//! USB Attached SCSI over usbfs. Each command gets its own bulk stream, so the
//! drive works on several at once instead of one per round trip.

use std::io;
use std::os::fd::RawFd;
use std::ptr;
use std::time::{Duration, Instant};

use crate::scsi::{Data, Failure, Protocol};
use crate::usbfs::{self, TIMEOUT_MS, Urb};

const IU_COMMAND: u8 = 0x01;
const IU_SENSE: u8 = 0x03;
const IU_RESPONSE: u8 = 0x04;
const CHECK_CONDITION: u8 = 0x02;
/// Commands in flight at once, at most.
const QUEUE: usize = 16;
/// Room for any status IU: one full packet, so a long one cannot overflow.
const STATUS_BYTES: usize = 1024;

/// The pipes of a UAS alternate setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pipes {
    pub alt: u8,
    pub command: u8,
    pub status: u8,
    pub data_in: u8,
    pub data_out: u8,
}

/// Find the UAS alternate setting of `interface` in a device's raw
/// descriptors, with each endpoint's role from its pipe usage descriptor.
pub fn find_pipes(raw: &[u8], interface: u8) -> Option<Pipes> {
    let mut alt = None;
    let mut roles = [None; 4];
    let mut endpoint = None;
    let mut rest = raw;
    while let [len, kind, ..] = *rest {
        let len = usize::from(len);
        let descriptor = rest.get(..len).filter(|_| len >= 2)?;
        match (kind, descriptor) {
            (4, [_, _, number, setting, _, class, subclass, protocol, ..]) => {
                if alt.is_some() && roles.iter().all(Option::is_some) {
                    break;
                }
                let uas = *number == interface && (*class, *subclass, *protocol) == (8, 6, 0x62);
                alt = uas.then_some(*setting);
                roles = [None; 4];
                endpoint = None;
            }
            (5, [_, _, address, ..]) => endpoint = Some(*address),
            (0x24, [_, _, pipe @ 1..=4, ..]) if alt.is_some() => {
                roles[usize::from(*pipe) - 1] = endpoint;
            }
            _ => {}
        }
        rest = &rest[len..];
    }
    let [Some(command), Some(status), Some(data_in), Some(data_out)] = roles else {
        return None;
    };
    Some(Pipes {
        alt: alt?,
        command,
        status,
        data_in,
        data_out,
    })
}

/// A claimed interface switched to its UAS setting, with streams allocated.
// ponytail: no task management or reset recovery; a transport error faults the
// volume until Eject resets the drive. Add ABORT TASK and LOGICAL UNIT RESET if
// drives need recovery in place.
pub struct Uas {
    fd: RawFd,
    pipes: Pipes,
    depth: usize,
}

impl Uas {
    /// The descriptor stays owned by the Kotlin `UsbDeviceConnection`, which must outlive this value.
    pub fn open(fd: RawFd, interface: u8, pipes: Pipes) -> io::Result<Self> {
        usbfs::set_interface(fd, interface, pipes.alt)?;
        let granted = usbfs::alloc_streams(
            fd,
            QUEUE as u32,
            [pipes.status, pipes.data_in, pipes.data_out],
        )?;
        if granted == 0 {
            return Err(io::Error::other("USB host granted no UAS streams"));
        }
        Ok(Self {
            fd,
            pipes,
            depth: (granted as usize).min(QUEUE),
        })
    }

    /// Queue up to `depth` commands and wait for all of them. Stream IDs, and
    /// so tags, run from 1.
    fn queue(&mut self, commands: &mut [(&[u8], Data<'_>)]) -> Result<Vec<usize>, Failure> {
        let count = commands.len();
        let mut ius = vec![[0u8; 32]; count];
        let mut statuses = vec![[0u8; STATUS_BYTES]; count];
        // Three URBs per command: status, data (unused without data), command.
        let mut urbs = Vec::with_capacity(3 * count);
        for (i, (cdb, data)) in commands.iter_mut().enumerate() {
            let tag = i as u16 + 1;
            let iu = &mut ius[i];
            iu[0] = IU_COMMAND;
            iu[2..4].copy_from_slice(&tag.to_be_bytes());
            iu[16..16 + cdb.len()].copy_from_slice(cdb);
            let stream = u32::from(tag);
            urbs.push(Urb::bulk(
                self.pipes.status,
                statuses[i].as_mut_ptr().cast(),
                STATUS_BYTES,
                stream,
            )?);
            let (endpoint, buffer, len) = match data {
                Data::None => (0, ptr::null_mut(), 0),
                Data::In(buffer) => (self.pipes.data_in, buffer.as_mut_ptr().cast(), buffer.len()),
                Data::Out(buffer) => (
                    self.pipes.data_out,
                    buffer.as_ptr().cast_mut().cast(),
                    buffer.len(),
                ),
            };
            urbs.push(Urb::bulk(endpoint, buffer, len, stream)?);
            urbs.push(Urb::bulk(
                self.pipes.command,
                iu.as_mut_ptr().cast(),
                iu.len(),
                0,
            )?);
        }
        let base = urbs.as_mut_ptr();
        let has_data = |slot: usize| !matches!(commands[slot / 3].1, Data::None);
        let mut pending = vec![false; urbs.len()];
        let in_flight = |pending: &[bool]| -> Vec<*mut Urb> {
            pending
                .iter()
                .enumerate()
                .filter(|&(_, &waiting)| waiting)
                // SAFETY: in bounds of `urbs`.
                .map(|(slot, _)| unsafe { base.add(slot) })
                .collect()
        };

        for slot in 0..urbs.len() {
            if slot % 3 == 1 && !has_data(slot) {
                continue;
            }
            // SAFETY: `urbs`, `ius`, `statuses` and the callers' buffers are
            // neither moved nor freed until every submitted URB is reaped below.
            if let Err(error) = unsafe { usbfs::submit(self.fd, base.add(slot)) } {
                usbfs::cancel(self.fd, &in_flight(&pending));
                return Err(error.into());
            }
            pending[slot] = true;
        }

        let deadline = Instant::now() + Duration::from_millis(TIMEOUT_MS.into());
        while pending.contains(&true) {
            let reaped = match usbfs::reap(self.fd, deadline) {
                Ok(reaped) => reaped,
                Err(error) => {
                    usbfs::cancel(self.fd, &in_flight(&pending));
                    return Err(error.into());
                }
            };
            let slot = (reaped as usize - base as usize) / size_of::<Urb>();
            pending[slot] = false;
            // A failed command ends with its status; its data may never come.
            if slot.is_multiple_of(3) && pending[slot + 1] {
                // SAFETY: the status URB was reaped, so the kernel is done with it.
                let urb = unsafe { &*base.add(slot) };
                let tag = (slot / 3) as u16 + 1;
                let good = urb
                    .result()
                    .is_ok_and(|got| check_status(&statuses[slot / 3][..got], tag).is_ok());
                if !good {
                    // SAFETY: the data URB is still submitted; the loop reaps it.
                    unsafe { usbfs::discard(self.fd, base.add(slot + 1)) };
                }
            }
        }

        let mut moved = Vec::with_capacity(count);
        for i in 0..count {
            urbs[3 * i + 2].result()?;
            let got = urbs[3 * i].result()?;
            check_status(&statuses[i][..got], i as u16 + 1)?;
            moved.push(if has_data(3 * i + 1) {
                urbs[3 * i + 1].result()?
            } else {
                0
            });
        }
        Ok(moved)
    }
}

impl Protocol for Uas {
    fn command(&mut self, cdb: &[u8], data: &mut Data<'_>) -> Result<usize, Failure> {
        Ok(self.queue(&mut [(cdb, data.reborrow())])?[0])
    }

    fn commands(&mut self, batch: &mut [(&[u8], Data<'_>)]) -> Result<Vec<usize>, Failure> {
        let mut moved = Vec::with_capacity(batch.len());
        for window in batch.chunks_mut(self.depth) {
            moved.extend(self.queue(window)?);
        }
        Ok(moved)
    }
}

/// Check a status IU for command `tag`: a sense IU with GOOD status passes.
fn check_status(iu: &[u8], tag: u16) -> Result<(), Failure> {
    match *iu {
        [IU_SENSE, _, high, low, _, _, status, ..]
            if iu.len() >= 16 && u16::from_be_bytes([high, low]) == tag =>
        {
            if status == 0 {
                return Ok(());
            }
            let len = usize::from(u16::from_be_bytes([iu[14], iu[15]]));
            let sense = &iu[16..(16 + len).min(iu.len())];
            match *sense {
                // Descriptor format.
                [code, key, asc, ascq, ..] if status == CHECK_CONDITION && code & 0x7e == 0x72 => {
                    Err(Failure::Sense {
                        key: key & 0x0f,
                        asc,
                        ascq,
                    })
                }
                // Fixed format.
                [_, _, key, ..] if status == CHECK_CONDITION && sense.len() >= 14 => {
                    Err(Failure::Sense {
                        key: key & 0x0f,
                        asc: sense[12],
                        ascq: sense[13],
                    })
                }
                _ => Err(
                    io::Error::other(format!("USB disk returned SCSI status {status:#04x}")).into(),
                ),
            }
        }
        [IU_RESPONSE, ..] if iu.len() >= 8 => Err(io::Error::other(format!(
            "USB disk rejected a UAS command: response {:#04x}",
            iu[7]
        ))
        .into()),
        _ => Err(io::Error::other("USB disk sent an invalid UAS status").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The configuration descriptor of an OCZ Vertex 4 enclosure (13fd:5917).
    const VERTEX_4: &str = "09027900010100807009040000020806500007058102000400063007000000070502020004000630070000000904000104080662000705040200040006300000000004240100070583020004000630000500000424020007050202000400063007050000042404000705810200040006300705000004240300";

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn finds_uas_pipes_by_their_usage_descriptors() {
        let pipes = find_pipes(&bytes(VERTEX_4), 0).unwrap();
        assert_eq!(
            pipes,
            Pipes {
                alt: 1,
                command: 0x04,
                status: 0x83,
                data_in: 0x81,
                data_out: 0x02
            }
        );
        assert_eq!(find_pipes(&bytes(VERTEX_4), 1), None);
        // The Bulk-Only setting alone has no UAS pipes.
        assert_eq!(find_pipes(&bytes(&VERTEX_4[..2 * 0x2d]), 0), None);
    }

    #[test]
    fn decodes_status_ius() {
        let mut good = [0u8; 16];
        good[0] = IU_SENSE;
        good[3] = 2;
        assert!(check_status(&good, 2).is_ok());
        assert!(check_status(&good, 3).is_err());

        let mut sense = vec![0u8; 16 + 18];
        sense[0] = IU_SENSE;
        sense[3] = 1;
        sense[6] = CHECK_CONDITION;
        sense[15] = 18;
        sense[16] = 0x70;
        sense[18] = 0x06;
        sense[28] = 0x28;
        assert!(matches!(
            check_status(&sense, 1),
            Err(Failure::Sense {
                key: 6,
                asc: 0x28,
                ascq: 0
            })
        ));

        let response = [IU_RESPONSE, 0, 0, 1, 0, 0, 0, 0x02];
        assert!(matches!(check_status(&response, 1), Err(Failure::Io(_))));
    }
}
