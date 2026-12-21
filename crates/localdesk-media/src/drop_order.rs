use std::ops::{Deref, DerefMut};

/// The dependent resource is always destroyed while its backing state is live.
/// Rust drops fields in declaration order, including on initialization failure.
pub(super) struct DropOrder<T, U> {
    primary: T,
    backing: U,
}

impl<T, U> DropOrder<T, U> {
    pub(super) fn new(primary: T, backing: U) -> Self {
        Self { primary, backing }
    }

    pub(super) fn try_init<E>(
        primary: T,
        backing: U,
        init: impl FnOnce(&mut T, &mut U) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut owner = Self::new(primary, backing);
        init(&mut owner.primary, &mut owner.backing)?;
        Ok(owner)
    }

    pub(super) fn backing(&self) -> &U {
        &self.backing
    }
}

impl<T, U> Deref for DropOrder<T, U> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.primary
    }
}

impl<T, U> DerefMut for DropOrder<T, U> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.primary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    struct Probe(&'static str, Rc<RefCell<Vec<&'static str>>>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.1.borrow_mut().push(self.0);
        }
    }

    fn check_order(fail: bool) {
        let log = Rc::new(RefCell::new(Vec::new()));
        let owner = DropOrder::try_init(
            Probe("codec", log.clone()),
            Probe("hardware", log.clone()),
            |_, _| if fail { Err(()) } else { Ok(()) },
        );
        assert_eq!(owner.is_err(), fail);
        if !fail {
            assert!(log.borrow().is_empty());
        }
        drop(owner);
        assert_eq!(*log.borrow(), ["codec", "hardware"]);
        assert_eq!(Rc::strong_count(&log), 1);
    }

    #[test]
    fn codec_drops_before_hardware() {
        check_order(false);
    }

    #[test]
    fn failed_initialization_drops_codec_before_hardware() {
        check_order(true);
    }
}
