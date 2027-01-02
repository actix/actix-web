use std::{cell::RefCell, ops, rc::Rc};

use bitflags::bitflags;
use http::HeaderValue;

/// Legacy mutually-exclusive view of a connection's options.
///
/// A closing request can also have upgrade intent; inspect the request's upgrade status
/// separately from this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionType {
    /// Close connection after response.
    Close,

    /// Keep connection alive after response.
    KeepAlive,

    /// Connection is upgraded to different type.
    Upgrade,
}

bitflags! {
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Flags: u8 {
        const CLOSE       = 0b0000_0001;
        const KEEP_ALIVE  = 0b0000_0010;
        const UPGRADE     = 0b0000_0100;
        const EXPECT      = 0b0000_1000;
        const NO_CHUNKING = 0b0001_0000;
        const CAMEL_CASE  = 0b0010_0000;

        const CONNECTION = Self::CLOSE.bits() | Self::KEEP_ALIVE.bits() | Self::UPGRADE.bits();
    }
}

impl Flags {
    pub(crate) fn from_connection_type(ctype: ConnectionType) -> Self {
        match ctype {
            ConnectionType::Close => Self::CLOSE,
            ConnectionType::KeepAlive => Self::KEEP_ALIVE,
            ConnectionType::Upgrade => Self::UPGRADE,
        }
    }

    /// Parse all connection options independently; close does not erase upgrade intent.
    pub(crate) fn from_connection_header(value: &HeaderValue) -> Self {
        let mut flags = Self::empty();

        if let Ok(value) = value.to_str() {
            for option in value.split(',').map(str::trim) {
                if option.eq_ignore_ascii_case("close") {
                    flags.insert(Self::CLOSE);
                } else if option.eq_ignore_ascii_case("keep-alive") {
                    flags.insert(Self::KEEP_ALIVE);
                } else if option.eq_ignore_ascii_case("upgrade") {
                    flags.insert(Self::UPGRADE);
                }
            }
        }

        flags
    }

    /// Project independent options onto the legacy mutually-exclusive public type.
    pub(crate) fn connection_type(self) -> Option<ConnectionType> {
        if self.contains(Self::CLOSE) {
            Some(ConnectionType::Close)
        } else if self.contains(Self::UPGRADE) {
            Some(ConnectionType::Upgrade)
        } else if self.contains(Self::KEEP_ALIVE) {
            Some(ConnectionType::KeepAlive)
        } else {
            None
        }
    }
}

#[doc(hidden)]
pub trait Head: Default + 'static {
    fn clear(&mut self);

    fn with_pool<F, R>(f: F) -> R
    where
        F: FnOnce(&MessagePool<Self>) -> R;
}

pub struct Message<T: Head> {
    /// Rc here should not be cloned by anyone.
    /// It's used to reuse allocation of T and no shared ownership is allowed.
    head: Rc<T>,
}

impl<T: Head> Message<T> {
    /// Get new message from the pool of objects
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        T::with_pool(MessagePool::get_message)
    }
}

impl<T: Head> ops::Deref for Message<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.head.as_ref()
    }
}

impl<T: Head> ops::DerefMut for Message<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Rc::get_mut(&mut self.head).expect("Multiple copies exist")
    }
}

impl<T: Head> Drop for Message<T> {
    fn drop(&mut self) {
        T::with_pool(|p| p.release(Rc::clone(&self.head)))
    }
}

/// Generic `Head` object pool.
#[doc(hidden)]
pub struct MessagePool<T: Head>(RefCell<Vec<Rc<T>>>);

impl<T: Head> MessagePool<T> {
    pub(crate) fn create() -> MessagePool<T> {
        MessagePool(RefCell::new(Vec::with_capacity(128)))
    }

    /// Get message from the pool
    #[inline]
    fn get_message(&self) -> Message<T> {
        #[cold]
        fn alloc_message<T: Head>() -> Message<T> {
            Message {
                head: Rc::new(T::default()),
            }
        }

        if let Some(mut msg) = self.0.borrow_mut().pop() {
            // Message is put in pool only when it's the last copy.
            // which means it's guaranteed to be unique when popped out.
            Rc::get_mut(&mut msg)
                .expect("Multiple copies exist")
                .clear();
            Message { head: msg }
        } else {
            alloc_message()
        }
    }

    #[inline]
    /// Release message instance
    fn release(&self, msg: Rc<T>) {
        let pool = &mut self.0.borrow_mut();
        if pool.len() < 128 {
            pool.push(msg);
        }
    }
}
