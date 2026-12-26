//! The windows drawn into memory, for what only shows under the pointer.

use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, VecModel};

use crate::ui::{DetailsWindow, FileRow, RowKind};

const SIZE: (u32, u32) = (1180, 700);

struct InMemory(Rc<MinimalSoftwareWindow>);

impl Platform for InMemory {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// How many bright pixels a part of the window has with the pointer at this point.
fn bright(window: &MinimalSoftwareWindow, pointer: (f32, f32), left: u32, top: u32, side: u32) -> usize {
    window.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(pointer.0, pointer.1) });
    window.request_redraw();
    let mut pixels = vec![PremultipliedRgbaColor::default(); (SIZE.0 * SIZE.1) as usize];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, SIZE.0 as usize);
    });
    let area = (top..top + side).flat_map(|y| (left..left + side).map(move |x| (y * SIZE.0 + x) as usize));
    area.filter(|&at| pixels[at].red > 150 && pixels[at].green > 150).count()
}

#[test]
fn the_dots_of_a_row_stay_under_the_pointer() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(InMemory(window.clone()))).unwrap();
    let details = DetailsWindow::new().unwrap();
    details.set_dark(true);
    let row = FileRow { kind: RowKind::File, name: "a.txt".into(), ..Default::default() };
    details.set_files(ModelRc::new(VecModel::from(vec![row; 3])));
    details.show().unwrap();
    window.set_size(PhysicalSize::new(SIZE.0, SIZE.1));

    // The list begins below the title bar and the box for the transfer: the first row is at 320.
    let (dots, middle) = (SIZE.0 as f32 - 14.0 - 27.0, 338.0);
    let seen = |pointer| bright(&window, pointer, dots as u32 - 9, middle as u32 - 9, 18);
    assert_eq!(seen((400.0, 100.0)), 0, "elsewhere they are hidden");
    let shown = seen((400.0, middle));
    assert!(shown > 0, "the pointer is on the row");
    assert!(seen((dots, middle)) >= shown, "the pointer is on the dots");
    assert!(seen((14.0 + 22.0, middle)) >= shown, "the pointer is on the box in front");
    assert_eq!(seen((400.0, 100.0)), 0);
}
