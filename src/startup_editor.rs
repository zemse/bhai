//! The prompt while the session is being built. Enter never submits here.

use super::{Modes, take_terminal, title};
use crate::input::Editor;
use anyhow::{Context, Result};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::widgets::{Block, Paragraph};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tui_input::backend::crossterm::to_input_request;

struct Screen {
    terminal: Option<ratatui::DefaultTerminal>,
    modes: Modes,
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.terminal.is_some() {
            self.modes.release();
            title::pop();
            let _ = ratatui::try_restore();
        }
    }
}

pub(super) struct StartupEditor {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<(Screen, Editor)>>>,
    repaint: tokio::task::JoinHandle<()>,
}

impl StartupEditor {
    pub(super) fn start(draft: Editor) -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut reattached = signal(SignalKind::user_defined1())?;
        let (terminal, modes) = take_terminal()?;
        let screen = Screen {
            terminal: Some(terminal),
            modes,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stop);
        let reset = Arc::new(AtomicBool::new(false));
        let redraw = Arc::clone(&reset);
        let worker = thread::Builder::new()
            .name("bhai-startup-editor".into())
            .spawn(move || run(screen, draft, &done, &reset))?;
        let repaint = tokio::spawn(async move {
            while reattached.recv().await.is_some() {
                redraw.store(true, Ordering::Relaxed);
            }
        });
        Ok(Self {
            stop,
            worker: Some(worker),
            repaint,
        })
    }

    fn join(&mut self) -> Result<(Screen, Editor)> {
        self.repaint.abort();
        self.stop.store(true, Ordering::Relaxed);
        self.worker
            .take()
            .context("startup editor already stopped")?
            .join()
            .map_err(|_| anyhow::anyhow!("startup editor panicked"))?
    }

    pub(super) fn finish(mut self) -> Result<(ratatui::DefaultTerminal, Modes, Editor)> {
        let (mut screen, draft) = self.join()?;
        Ok((
            screen.terminal.take().expect("startup owns terminal"),
            screen.modes,
            draft,
        ))
    }

    pub(super) fn release(mut self) -> Result<Editor> {
        self.join().map(|(_, draft)| draft)
    }
}

impl Drop for StartupEditor {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.join();
        }
    }
}

fn run(
    mut screen: Screen,
    mut draft: Editor,
    done: &AtomicBool,
    reset: &AtomicBool,
) -> Result<(Screen, Editor)> {
    let terminal = screen.terminal.as_mut().expect("startup owns terminal");
    let mut dirty = true;
    while !done.load(Ordering::Relaxed) {
        if reset.swap(false, Ordering::Relaxed) {
            terminal.clear()?;
            dirty = true;
        }
        if dirty {
            draw(terminal, &mut draft)?;
            dirty = false;
        }
        if event::poll(Duration::from_millis(16))? && !done.load(Ordering::Relaxed) {
            dirty = edit(&mut draft, event::read()?);
        }
    }
    Ok((screen, draft))
}

fn edit(draft: &mut Editor, event: Event) -> bool {
    match event {
        Event::Resize(..) => true,
        Event::Paste(text) => {
            draft.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
            true
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if key.code == KeyCode::Enter {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    draft.newline();
                    return true;
                }
                return false;
            }
            if let Some(request) = to_input_request(&Event::Key(key)) {
                draft.handle(request, key.modifiers.contains(KeyModifiers::SHIFT));
                return true;
            }
            false
        }
        _ => false,
    }
}

fn draw(terminal: &mut ratatui::DefaultTerminal, draft: &mut Editor) -> std::io::Result<()> {
    use ratatui::layout::{Constraint, Layout};
    use ratatui::text::Line;
    terminal.draw(|frame| {
        let [_, prompt, status] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Max(5),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let block = Block::bordered().title(" › ");
        let inner = block.inner(prompt);
        frame.render_widget(block, prompt);
        frame.render_widget(
            Paragraph::new("Starting session... Enter submits once ready"),
            status,
        );
        if inner.is_empty() {
            return;
        }
        let width = inner.width as usize;
        let top = draft.top_from(inner.height as usize, width, 0);
        let rows: Vec<_> = draft
            .rows_from(width, 0)
            .into_iter()
            .skip(top)
            .map(|row| Line::from(row.text))
            .collect();
        frame.render_widget(Paragraph::new(rows), inner);
        let (row, col) = draft.cursor_position_from(width, 0);
        frame.set_cursor_position((
            inner.x + col.min(width - 1) as u16,
            inner.y + row.saturating_sub(top).min(inner.height as usize - 1) as u16,
        ));
    })?;
    Ok(())
}
