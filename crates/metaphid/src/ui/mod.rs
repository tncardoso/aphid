mod app;
mod browser;
mod editor;
mod row;
pub mod text;

use std::backtrace::Backtrace;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use iocraft::prelude::*;

use self::app::App;
use self::row::{Row, Style};
use crate::harness::claude::Claude;
use crate::namespace::Location;
use crate::signals;

const POLL: Duration = Duration::from_millis(50);
const PANICKED: u8 = 101;

static PANIC: Mutex<Option<String>> = Mutex::new(None);

type Shared = Arc<Mutex<App>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn run(location: Location, cwd: String) -> Result<ExitCode> {
    let app = Arc::new(Mutex::new(App::new(location, Claude::from_env(), cwd)?));
    // What a panic prints on the alternate screen is lost with it. Keep the
    // report, and leave the screen also when another thread panics.
    std::panic::set_hook(Box::new(|info| {
        *lock(&PANIC) = Some(format!("{info}\n{}", Backtrace::capture()));
        signals::request_quit();
    }));
    let screen = catch_unwind(AssertUnwindSafe(|| {
        smol::block_on(
            element!(Screen(app: Some(Arc::clone(&app))))
                .render_loop()
                .fullscreen()
                .disable_mouse_capture()
                .enable_bracketed_paste()
                .ignore_ctrl_c(),
        )
    }));
    // The terminal is back. This stops the turn, if one runs here.
    drop(app);
    if let Some(report) = lock(&PANIC).take() {
        eprintln!("{report}");
        return Ok(ExitCode::from(PANICKED));
    }
    if let Ok(result) = screen {
        result?;
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Default, Props)]
struct ScreenProps {
    app: Option<Shared>,
}

#[component]
fn Screen(props: &ScreenProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let (width, height) = hooks.use_terminal_size();
    let mut frame = hooks.use_state(|| 0_u64);
    let system = hooks.use_context::<SystemContext>().clone();
    let Some(app) = props.app.clone() else {
        unreachable!("run gives the app");
    };
    hooks.use_future({
        let app = Arc::clone(&app);
        async move {
            loop {
                smol::Timer::after(POLL).await;
                if lock(&app).poll() {
                    frame += 1;
                }
            }
        }
    });
    hooks.use_terminal_events({
        let app = Arc::clone(&app);
        move |event| {
            let mut app = lock(&app);
            app.event(event);
            app.poll();
            frame += 1;
        }
    });
    let mut app = lock(&app);
    if app.exit {
        system.exit();
    }
    let rows = app.render(usize::from(width), usize::from(height));
    element! {
        View(width, height, flex_direction: FlexDirection::Column) {
            #(rows.into_iter().map(|row| element! {
                View(width, height: 1) {
                    MixedText(contents: content(row), wrap: TextWrap::NoWrap)
                }
            }))
        }
    }
}

/// The terminal's own colors, with cyan for what is yours to act on: your
/// messages, the tools at work, the line you are at.
fn content(row: Row) -> Vec<MixedTextContent> {
    row.into_iter()
        .map(|part| {
            let content = MixedTextContent::new(part.text);
            match part.style {
                Style::Plain => content,
                Style::Strong => content.weight(Weight::Bold),
                Style::Dim => content.color(Color::DarkGrey),
                Style::Accent => content.color(Color::DarkCyan),
                Style::Problem => content.color(Color::DarkYellow),
                Style::Cursor => content.invert(),
            }
        })
        .collect()
}
