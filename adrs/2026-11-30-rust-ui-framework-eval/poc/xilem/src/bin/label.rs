use xilem::style::Style as _;
use xilem::view::{Axis, flex, label};
use xilem::winit::error::EventLoopError;
use xilem::{Color, EventLoop, WidgetView, WindowOptions, Xilem};

fn app_logic(_: &mut ()) -> impl WidgetView<()> + use<> {
    flex(
        Axis::Vertical,
        (label("HELLO WORLD")
            .text_size(40.0)
            .color(Color::from_rgb8(0, 0, 0)),),
    )
    .background_color(Color::from_rgb8(255, 255, 255))
    .padding(40.0)
}

fn main() -> Result<(), EventLoopError> {
    Xilem::new_simple((), app_logic, WindowOptions::new("label probe"))
        .run_in(EventLoop::with_user_event())?;
    Ok(())
}
