mod caps;

pub use caps::{AbsCaps, KeyCaps, PropertyCaps, RelCaps, Repeat};

use crate::abs::{AbsAxis, AbsEvent, ToolType};
use crate::bus::BusType;
use crate::convert::Convert;
use crate::device::DeviceSpec;
use crate::evdev::Evdev;
use crate::event::Event;
use crate::glue;
use crate::key::{Key, KeyEvent};
use crate::registry::{Entry, Handle, Registry};
use crate::rel::{RelAxis, RelEvent};
use crate::sync::SyncEvent;
use crate::writer::Writer;

use std::collections::VecDeque;
use std::ffi::CStr;
use std::fs;
use std::io::{Error, ErrorKind};
use std::mem::MaybeUninit;
use std::path::Path;
use thiserror::Error;

pub struct Interceptor {
    evdev: Evdev,
    writer: Writer,
    bus_type: BusType,
    // The state of `read` is stored here to make it cancel safe.
    events: VecDeque<Event>,
    writing: Option<(u16, u16, i32)>,

    _reader_handle: Handle,
    _writer_handle: Handle,
}

impl Interceptor {
    #[tracing::instrument(fields(path = ?self.writer.path()), skip(self))]
    pub async fn read(&mut self) -> Result<Event, Error> {
        if let Some((r#type, code, value)) = self.writing {
            tracing::trace!("Resuming interrupted write");

            self.writer.write_raw(r#type, code, value).await?;
            self.writing = None;
        }

        while !matches!(self.events.back(), Some(Event::Sync(SyncEvent::All))) {
            let (r#type, code, value) = self.read_raw().await?;

            if r#type as u32 == glue::EV_SYN && code as u32 == glue::SYN_DROPPED {
                tracing::warn!("Events dropped, resyncing device state");

                self.resync()?;
                continue;
            }

            if let Some(event) = Self::translate(r#type, code, value) {
                self.events.push_back(event);
                continue;
            }

            self.writing = Some((r#type, code, value));
            self.writer.write_raw(r#type, code, value).await?;
            self.writing = None;
        }

        Ok(self.events.pop_front().unwrap())
    }

    fn translate(r#type: u16, code: u16, value: i32) -> Option<Event> {
        match r#type as _ {
            glue::EV_REL => {
                RelAxis::from_raw(code).map(|axis| Event::Rel(RelEvent { axis, value }))
            }
            glue::EV_ABS => match code as _ {
                glue::ABS_MT_TOOL_TYPE => {
                    ToolType::from_raw(value).map(|value| AbsEvent::MtToolType { value })
                }
                _ => AbsAxis::from_raw(code).map(|axis| AbsEvent::Axis { axis, value }),
            }
            .map(Event::Abs),
            glue::EV_KEY if value == 0 || value == 1 => Key::from_raw(code).map(|key| {
                Event::Key(KeyEvent {
                    key,
                    down: value == 1,
                })
            }),
            glue::EV_SYN => match code as _ {
                glue::SYN_REPORT => Some(Event::Sync(SyncEvent::All)),
                glue::SYN_MT_REPORT => Some(Event::Sync(SyncEvent::Mt)),
                _ => None,
            },
            _ => None,
        }
    }

    fn resync(&mut self) -> Result<(), Error> {
        loop {
            match self.next_event(glue::libevdev_read_flag_LIBEVDEV_READ_FLAG_SYNC) {
                Ok((r#type, code, value)) => {
                    if let Some(event) = Self::translate(r#type, code, value) {
                        self.events.push_back(event);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err),
            }
        }
    }

    pub async fn write(&mut self, event: &Event) -> Result<(), Error> {
        self.writer.write(event).await
    }

    pub fn name(&self) -> &CStr {
        self.evdev.name()
    }

    pub fn vendor(&self) -> u16 {
        self.evdev.vendor()
    }

    pub fn product(&self) -> u16 {
        self.evdev.product()
    }

    pub fn version(&self) -> u16 {
        self.evdev.version()
    }

    pub fn bus_type(&self) -> BusType {
        self.bus_type
    }

    pub fn rel(&self) -> RelCaps<'_> {
        RelCaps::new(self)
    }

    pub fn abs(&self) -> AbsCaps<'_> {
        AbsCaps::new(self)
    }

    pub fn key(&self) -> KeyCaps<'_> {
        KeyCaps::new(self)
    }

    pub fn property(&self) -> PropertyCaps<'_> {
        PropertyCaps::new(self)
    }

    pub fn repeat(&self) -> Repeat {
        Repeat::new(self)
    }

    fn next_event(&self, flag: u32) -> Result<(u16, u16, i32), Error> {
        let mut event = MaybeUninit::uninit();
        let ret =
            unsafe { glue::libevdev_next_event(self.evdev.as_ptr(), flag, event.as_mut_ptr()) };

        if ret < 0 {
            // ENODEV means that the device got disconnected.
            // However, ErrorKind doesn't have support for it yet,
            // so translate to BrokenPipe here to not introduce
            // platform specific code to rkvm-server.
            let err = if ret == -libc::ENODEV {
                Error::new(ErrorKind::BrokenPipe, "Device disconnected")
            } else {
                Error::from_raw_os_error(-ret)
            };

            return Err(err);
        }

        let event = unsafe { event.assume_init() };
        Ok((event.type_, event.code, event.value))
    }

    async fn read_raw(&mut self) -> Result<(u16, u16, i32), Error> {
        let file = self.evdev.file().unwrap();

        loop {
            let result = file
                .readable()
                .await?
                .try_io(|_| self.next_event(glue::libevdev_read_flag_LIBEVDEV_READ_FLAG_NORMAL));

            match result {
                Ok(result) => return result,
                Err(_) => continue, // This means it would block.
            }
        }
    }

    #[tracing::instrument(skip(registry, device_allowlist))]
    pub(crate) async fn open(
        path: &Path,
        registry: &Registry,
        device_allowlist: &[DeviceSpec],
    ) -> Result<Self, OpenError> {
        let evdev = Evdev::open(path).await?;

        if !device_allowlist.is_empty()
            && !device_allowlist
                .iter()
                .any(|spec| spec.matches(evdev.name(), evdev.vendor(), evdev.product()))
        {
            return Err(OpenError::NotMatchingAllowlist);
        }

        // Reject the device before creating a clone of it, so that we don't have to destroy one.
        let bus_type = unsafe { glue::libevdev_get_id_bustype(evdev.as_ptr()) } as u16;
        let Some(bus_type) = BusType::from_raw(bus_type) else {
            return Err(OpenError::BusType(bus_type));
        };

        let metadata = evdev.file().unwrap().get_ref().metadata()?;

        let reader_handle = registry
            .register(Entry::from_metadata(&metadata))
            .ok_or(OpenError::NotAppliable)?;

        // "Upon binding to a device or resuming from suspend, a driver must report
        // the current switch state. This ensures that the device, kernel, and userspace
        // state is in sync."
        // We have no way of knowing that.
        let sw = unsafe { glue::libevdev_has_event_type(evdev.as_ptr(), glue::EV_SW) };
        if sw == 1 {
            return Err(OpenError::NotAppliable);
        }

        // Some buggy kernels can report nonsense abs info, so check for it and disable the axes.
        for i in 0..glue::ABS_CNT {
            let abs_info = unsafe { glue::libevdev_get_abs_info(evdev.as_ptr(), i).as_ref() };
            let abs_info = match abs_info {
                Some(abs_info) => abs_info,
                None => continue,
            };

            // See Linux source at drivers/input/misc/uinput.c#L408 commit 93f5de5f648d2b1ce3540a4ac71756d4a852dc23.

            let min = abs_info.minimum;
            let max = abs_info.maximum;

            if (min != 0 || max != 0) && max < min {
                tracing::warn!(
                    %min,
                    %max,
                    axis = %i,
                    "Detected nonsense min and max values for absolute axis, disabling it",
                );

                let ret =
                    unsafe { glue::libevdev_disable_event_code(evdev.as_ptr(), glue::EV_ABS, i) };

                if ret < 0 {
                    return Err(Error::from_raw_os_error(-ret).into());
                }
            }
        }

        let ret =
            unsafe { glue::libevdev_grab(evdev.as_ptr(), glue::libevdev_grab_mode_LIBEVDEV_GRAB) };

        if ret < 0 {
            // We do not use ErrorKind::ResourceBusy because it is a nightly-only API.
            let err = if ret == -libc::EBUSY {
                tracing::info!(
                    "Ignored {:?} because it is busy and can not be grabbed",
                    path
                );
                OpenError::NotAppliable
            } else {
                Error::from_raw_os_error(-ret).into()
            };

            return Err(err);
        }

        let writer = Writer::from_evdev(&evdev).await?;
        let path = writer
            .path()
            .ok_or_else(|| Error::new(ErrorKind::Other, "No syspath for writer"))?;

        let metadata = fs::metadata(path)?;
        let writer_handle = registry
            .register(Entry::from_metadata(&metadata))
            .ok_or_else(|| Error::new(ErrorKind::Other, "Writer already registered"))?;

        Ok(Self {
            evdev,
            writer,
            bus_type,
            events: VecDeque::new(),
            writing: None,

            _reader_handle: reader_handle,
            _writer_handle: writer_handle,
        })
    }
}

unsafe impl Send for Interceptor {}

#[derive(Error, Debug)]
pub(crate) enum OpenError {
    #[error("Not appliable")]
    NotAppliable,
    #[error("Device doesn't match allowlist")]
    NotMatchingAllowlist,
    #[error("Unknown bus type {0:#x}")]
    BusType(u16),
    #[error(transparent)]
    Io(#[from] Error),
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::key::Button;

    #[test]
    fn translate_maps_and_filters_events() {
        assert!(matches!(
            Interceptor::translate(glue::EV_REL as _, glue::REL_X as _, -3),
            Some(Event::Rel(RelEvent {
                axis: RelAxis::X,
                value: -3
            }))
        ));

        assert!(matches!(
            Interceptor::translate(glue::EV_KEY as _, glue::BTN_LEFT as _, 1),
            Some(Event::Key(KeyEvent {
                key: Key::Button(Button::Left),
                down: true
            }))
        ));

        assert!(matches!(
            Interceptor::translate(glue::EV_SYN as _, glue::SYN_REPORT as _, 0),
            Some(Event::Sync(SyncEvent::All))
        ));

        assert!(Interceptor::translate(glue::EV_KEY as _, glue::BTN_LEFT as _, 2).is_none());

        assert!(Interceptor::translate(glue::EV_REL as _, glue::REL_MAX as _, 1).is_none());
    }
}
