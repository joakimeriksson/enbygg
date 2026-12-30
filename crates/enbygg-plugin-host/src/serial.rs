//! Serial ports for plugins (a Z-Wave stick, an RS-485 adapter): raw bytes, 8 data bits, no
//! parity, 1 stop bit, no flow control. The plugin then uses the port like a TCP connection.

use enbygg_plugin::{ErrorKind, NetError};

use crate::net::{self, Stream};

/// Open `path` at `baud`.
#[cfg(unix)]
pub fn open(path: &str, baud: u32) -> Result<Box<dyn Stream>, NetError> {
    unix::open(path, baud).map(|p| Box::new(p) as Box<dyn Stream>)
}

#[cfg(not(unix))]
pub fn open(path: &str, _baud: u32) -> Result<Box<dyn Stream>, NetError> {
    Err(net::err(
        ErrorKind::Io,
        format!("{path}: serial ports are only supported on Linux and macOS"),
    ))
}

fn failed(path: &str, what: &str, e: impl std::fmt::Display) -> NetError {
    let text = e.to_string();
    let hint = if text.contains("ermission") {
        " (the user enbygg runs as needs to be in the `dialout` group)"
    } else if text.contains("No such file") {
        " (is the device plugged in? `ls /dev/serial/by-id/` lists serial devices)"
    } else {
        ""
    };
    net::err(ErrorKind::Io, format!("{path}: {what}: {text}{hint}"))
}

#[cfg(unix)]
pub(crate) mod unix {
    use std::fs::File;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use enbygg_plugin::NetError;
    use rustix::fs::{Mode, OFlags};
    use rustix::termios::{self, ControlModes, OptionalActions, QueueSelector, SpecialCodeIndex};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::unix::pipe;

    use super::failed;

    /// A serial port in tokio's reactor: one descriptor to read and a duplicate to write, through
    /// tokio's pipe types, which take any non-blocking descriptor without `unsafe`.
    pub struct Port {
        rx: pipe::Receiver,
        tx: pipe::Sender,
    }

    pub fn open(path: &str, baud: u32) -> Result<Port, NetError> {
        let fd = rustix::fs::open(
            path,
            OFlags::RDWR | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| failed(path, "could not open", e))?;
        let mut t = termios::tcgetattr(&fd).map_err(|e| failed(path, "not a serial port", e))?;
        t.make_raw();
        t.control_modes |= ControlModes::CLOCAL | ControlModes::CREAD;
        t.control_modes -= ControlModes::CSTOPB | ControlModes::PARENB;
        t.special_codes[SpecialCodeIndex::VMIN] = 0;
        t.special_codes[SpecialCodeIndex::VTIME] = 0;
        t.set_speed(baud)
            .map_err(|e| failed(path, &format!("{baud} baud is not supported"), e))?;
        termios::tcsetattr(&fd, OptionalActions::Now, &t)
            .map_err(|e| failed(path, "could not configure", e))?;
        // Whatever the device sent before we opened it belongs to no one.
        let _ = termios::tcflush(&fd, QueueSelector::IOFlush);
        Port::new(File::from(fd)).map_err(|e| failed(path, "could not watch", e))
    }

    impl Port {
        /// `file` must already be non-blocking.
        pub fn new(file: File) -> io::Result<Self> {
            let rx = pipe::Receiver::from_file_unchecked(file.try_clone()?)?;
            let tx = pipe::Sender::from_file_unchecked(file)?;
            Ok(Self { rx, tx })
        }
    }

    impl AsyncRead for Port {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.rx).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Port {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.tx).poll_write(cx, data)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.tx).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.tx).poll_shutdown(cx)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs::File;

    use rustix::fs::{OFlags, fcntl_setfl};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::unix::Port;

    #[tokio::test]
    async fn bytes_flow_both_ways_through_a_pseudo_terminal() {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let path = ptsname(&master, Vec::new()).unwrap();
        let path = path.to_str().unwrap().to_string();
        fcntl_setfl(&master, OFlags::NONBLOCK).unwrap();
        let mut device = Port::new(File::from(master)).unwrap();

        let mut port = super::open(&path, 115_200).unwrap();
        port.write_all(&[0x01, 0x03, 0x00, 0x15, 0xE9])
            .await
            .unwrap();
        let mut got = [0u8; 5];
        device.read_exact(&mut got).await.unwrap();
        assert_eq!(
            got,
            [0x01, 0x03, 0x00, 0x15, 0xE9],
            "raw: no byte translated"
        );

        device.write_all(&[0x06, 0x0D, 0x0A, 0x11]).await.unwrap();
        let mut got = [0u8; 4];
        port.read_exact(&mut got).await.unwrap();
        assert_eq!(got, [0x06, 0x0D, 0x0A, 0x11]);
    }

    #[test]
    fn a_missing_device_says_what_to_check() {
        let e = super::open("/dev/does-not-exist", 115_200).err().unwrap();
        assert!(
            e.message.contains("is the device plugged in?"),
            "{}",
            e.message
        );
    }

    #[test]
    fn a_file_that_is_no_serial_port_is_refused() {
        let e = super::open("/dev/null", 115_200).err().unwrap();
        assert!(e.message.contains("not a serial port"), "{}", e.message);
    }
}
