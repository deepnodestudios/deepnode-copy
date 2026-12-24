//! Lists of any length for Slint: a row is only made when it comes into view.

use std::cell::Cell;
use std::rc::Rc;

use slint::{Model, ModelNotify, ModelTracker};

pub struct Rows<T> {
    count: Cell<usize>,
    make: Box<dyn Fn(usize) -> Option<T>>,
    notify: ModelNotify,
}

impl<T> Rows<T> {
    pub fn new(make: impl Fn(usize) -> Option<T> + 'static) -> Rc<Self> {
        Rc::new(Self { count: Cell::new(0), make: Box::new(make), notify: ModelNotify::default() })
    }

    /// Everything may be different now.
    pub fn reset(&self, count: usize) {
        self.count.set(count);
        self.notify.reset();
    }

    pub fn changed(&self, row: usize) {
        if row < self.count.get() {
            self.notify.row_changed(row);
        }
    }

    pub fn all_changed(&self) {
        (0..self.count.get()).for_each(|row| self.notify.row_changed(row));
    }
}

impl<T> Model for Rows<T> {
    type Data = T;

    fn row_count(&self) -> usize {
        self.count.get()
    }

    fn row_data(&self, row: usize) -> Option<T> {
        (self.make)(row)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
