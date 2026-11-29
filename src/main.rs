//! mtgtuibuilder -- a terminal Magic deck builder with Cardmarket prices.

mod app;
mod card;
mod commander;
mod deck;
mod decklist;
mod edhrec;
mod images;
mod scryfall;
mod stats;
mod ui;

use anyhow::Result;
use app::App;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::event::{DisableFocusChange, EnableFocusChange};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use deck::Deck;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui_image::FontSize;
use ratatui_image::picker::{Picker, ProtocolType};
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const HELP: &str = "\
mtgtuibuilder -- terminal Magic deck builder

USAGE:
    mtgtuibuilder [DECKFILE] [OPTIONS]

ARGS:
    DECKFILE          Archidekt-format decklist to open or create

OPTIONS:
    -r, --refresh     Re-download the Scryfall bulk card data
    -h, --help        Show this help
        --doctor      Report what the preview will do in this terminal

ENV:
    MTGTUI_IMAGE_PROTOCOL   force kitty|sixel|iterm2|halfblocks for previews

Decks are plain text, round-trip with Archidekt and Moxfield:
    1x Sol Ring (ltc) 292 [Ramp]
";

fn main() -> Result<()> {
    let mut refresh = false;
    let mut path: Option<PathBuf> = None;

    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            "-r" | "--refresh" => refresh = true,
            "--doctor" => {
                doctor();
                return Ok(());
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option: {other}");
                std::process::exit(2);
            }
            other => path = Some(PathBuf::from(other)),
        }
    }

    // Ingestion runs before the alternate screen so its progress is visible
    // and a failure leaves a readable terminal.
    let mut progress = |msg: &str| {
        println!("{msg}");
        let _ = io::stdout().flush();
    };
    let db = scryfall::load(refresh, &mut progress)?;
    println!("{} cards ready.", db.len());

    let deck = match &path {
        Some(p) if p.exists() => decklist::load(p)?,
        Some(p) => Deck {
            path: Some(p.clone()),
            ..Default::default()
        },
        None => Deck::default(),
    };

    let mut app = App::new(db, deck);
    let picker = build_picker();
    app.picker = Some(picker);
    if let Some(stamp) = scryfall::cache_stamp() {
        app.status = format!("prices from {}", &stamp[..stamp.len().min(10)]);
    }
    if !refresh && let Some(age) = scryfall::cache_age().filter(|a| scryfall::is_stale(*a)) {
        app.start_db_refresh(age.as_secs() / 86_400);
    }

    let mut terminal = setup()?;
    let result = run(&mut terminal, &mut app);
    restore(&mut terminal)?;
    result
}

/// Builds the image picker without querying the terminal over stdin.
///
/// ratatui-image's `from_query_stdio` spawns a thread that enables raw mode,
/// reads a reply from stdin, then disables raw mode. If the terminal never
/// answers -- a bare TTY, a detached multiplexer, anything piped -- the call
/// times out but that thread keeps running: it holds stdin so the TUI receives
/// no keys, and it later disables the raw mode the TUI had switched on. The
/// font size comes from an ioctl instead and the protocol from the
/// environment, so nothing ever reads stdin behind the event loop's back.
fn build_picker() -> Picker {
    let (font_size, _source) = font_size();

    // Deprecated upstream in favour of `from_query_stdio`, which is precisely
    // the function whose orphaned thread breaks the event loop. `halfblocks`,
    // the other suggested replacement, would give up graphics entirely.
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(font_size);

    let chosen = choose_protocol(
        picker.protocol_type(),
        std::env::var("MTGTUI_IMAGE_PROTOCOL").ok().as_deref(),
        std::env::var_os("TMUX").is_some(),
        kitty_from_env(),
    );
    picker.set_protocol_type(chosen);
    picker
}

/// Picks the graphics protocol.
///
/// Kitty used to be downgraded to halfblocks under tmux: ratatui-image packed
/// a row of unicode placeholders into one cell, which tmux cannot carry, so
/// kitty produced no placement and the pane came up empty -- silently, since
/// `q=2` in the transmission suppresses every error kitty might report.
/// ratatui-image#201 emits one placeholder per cell instead, so kitty now
/// works under tmux and is kept there.
///
/// Halfblocks remain the fallback for terminals with no graphics protocol.
fn choose_protocol(
    detected: ProtocolType,
    forced: Option<&str>,
    in_tmux: bool,
    kitty_env: bool,
) -> ProtocolType {
    if let Some(f) = forced {
        match f.to_lowercase().as_str() {
            "kitty" => return ProtocolType::Kitty,
            "sixel" => return ProtocolType::Sixel,
            "iterm2" => return ProtocolType::Iterm2,
            "halfblocks" => return ProtocolType::Halfblocks,
            _ => {}
        }
    }
    // ratatui-image emits one kitty placeholder per cell (upstream PR #201),
    // which survives tmux, so being inside tmux no longer forces a downgrade.
    let _ = in_tmux;
    if matches!(detected, ProtocolType::Halfblocks) && kitty_env {
        return ProtocolType::Kitty;
    }
    detected
}

/// Cell size in pixels, and where the number came from.
///
/// This is not cosmetic: with kitty's unicode placeholders the image is
/// transmitted sized to a cell grid derived from it, so a wrong font size
/// makes the image span the wrong number of cells and land outside the
/// placeholders that are supposed to show it -- which looks like no image
/// at all rather than a badly scaled one.
fn font_size() -> (FontSize, &'static str) {
    if let Some(size) = crossterm::terminal::window_size()
        .ok()
        .filter(|w| w.width > 0 && w.height > 0 && w.columns > 0 && w.rows > 0)
        .map(|w| FontSize::new(w.width / w.columns, w.height / w.rows))
    {
        return (size, "ioctl");
    }

    // Terminals under tmux report no pixel size through the ioctl, but tmux
    // has queried the outer terminal itself and will hand over the answer.
    if std::env::var_os("TMUX").is_some()
        && let Some(size) = tmux_cell_size()
    {
        return (size, "tmux");
    }

    (FontSize::new(8, 16), "fallback")
}

fn tmux_cell_size() -> Option<FontSize> {
    let out = std::process::Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "#{client_cell_width}x#{client_cell_height}",
        ])
        .output()
        .ok()?;
    parse_cell_size(&String::from_utf8_lossy(&out.stdout))
}

fn parse_cell_size(s: &str) -> Option<FontSize> {
    let (w, h) = s.trim().split_once('x')?;
    let w: u16 = w.trim().parse().ok()?;
    let h: u16 = h.trim().parse().ok()?;
    // tmux reports zeroes when it has no answer from the outer terminal.
    (w > 0 && h > 0).then(|| FontSize::new(w, h))
}

fn kitty_from_env() -> bool {
    std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var("TERM").is_ok_and(|t| t.contains("kitty"))
}

/// Reports everything that decides whether a preview can render. Printed
/// rather than guessed at, because the failure mode -- an empty pane -- looks
/// identical no matter which stage broke.
fn doctor() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "<unset>".into());

    println!("terminal");
    println!("  TERM                  {}", env("TERM"));
    println!("  TERM_PROGRAM          {}", env("TERM_PROGRAM"));
    println!("  KITTY_WINDOW_ID       {}", env("KITTY_WINDOW_ID"));
    println!("  TMUX                  {}", env("TMUX"));
    println!("  MTGTUI_IMAGE_PROTOCOL {}", env("MTGTUI_IMAGE_PROTOCOL"));

    println!("\nwindow size (ioctl)");
    match crossterm::terminal::window_size() {
        Ok(w) => {
            println!("  cells                 {}x{}", w.columns, w.rows);
            println!("  pixels                {}x{}", w.width, w.height);
            if w.width == 0 || w.height == 0 {
                println!(
                    "  note                  no pixel size reported; font size falls back to 8x16"
                );
            }
        }
        Err(e) => println!("  failed                {e}"),
    }

    let (_, source) = font_size();
    let picker = build_picker();
    println!("\npreview");
    let font = picker.font_size();
    println!(
        "  font size             {}x{} (from {source})",
        font.width, font.height
    );
    println!("  protocol              {:?}", picker.protocol_type());
    if matches!(picker.protocol_type(), ProtocolType::Halfblocks)
        && std::env::var_os("TMUX").is_some()
    {
        println!("  note                  halfblocks under tmux: kitty graphics are dropped by");
        println!(
            "                        tmux passthrough. MTGTUI_IMAGE_PROTOCOL=kitty overrides."
        );
    }

    let dir = images::image_dir();
    let count = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    println!("\ncache");
    println!(
        "  cards                 {}",
        scryfall::cache_stamp().unwrap_or_else(|| "<none>".into())
    );
    println!("  images                {count} files in {}", dir.display());
}

fn setup() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Focus reporting drives image re-transmission when the pane becomes
    // visible again; see App::invalidate_image.
    execute!(stdout, EnterAlternateScreen, EnableFocusChange)?;
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

fn restore(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableFocusChange,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// How long the cursor must rest before the selected card's art is drawn.
/// Longer than a held key's repeat interval, short enough to feel immediate.
const IMAGE_SETTLE: Duration = Duration::from_millis(120);

fn run(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    let mut last_key = Instant::now() - IMAGE_SETTLE;
    loop {
        let rested = last_key.elapsed();
        app.tick_db();
        app.tick_images(rested >= IMAGE_SETTLE);
        app.tick_suggestions();
        terminal.draw(|f| ui::draw(f, app))?;

        // Poll rather than block so a resize repaints promptly, and wake
        // when the cursor settles so the art appears without another key.
        let wait = if rested < IMAGE_SETTLE {
            IMAGE_SETTLE - rested
        } else if app.image_pending() {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(250)
        };
        if !event::poll(wait)? {
            continue;
        }
        // Handle everything already queued before repainting: a held key
        // then moves several rows per frame instead of one.
        loop {
            match event::read()? {
                Event::Key(key) => {
                    // Windows terminals emit both press and release.
                    if key.kind == KeyEventKind::Press {
                        app.on_key(key);
                        last_key = Instant::now();
                    }
                }
                // Coming back into view: anything transmitted while hidden may
                // never have reached the terminal, so send it again.
                Event::FocusGained => app.invalidate_image(),
                _ => {}
            }
            if app.quit {
                return Ok(());
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_is_kept_under_tmux() {
        // ratatui-image emits per-cell placeholders, which do survive tmux --
        // so tmux no longer forces a downgrade.
        assert_eq!(
            choose_protocol(ProtocolType::Halfblocks, None, true, true),
            ProtocolType::Kitty
        );
    }

    #[test]
    fn kitty_is_used_outside_tmux() {
        assert_eq!(
            choose_protocol(ProtocolType::Halfblocks, None, false, true),
            ProtocolType::Kitty
        );
    }

    #[test]
    fn override_beats_the_tmux_default() {
        assert_eq!(
            choose_protocol(ProtocolType::Halfblocks, Some("kitty"), true, true),
            ProtocolType::Kitty
        );
        assert_eq!(
            choose_protocol(ProtocolType::Kitty, Some("halfblocks"), false, true),
            ProtocolType::Halfblocks
        );
    }

    #[test]
    fn unknown_override_is_ignored() {
        assert_eq!(
            choose_protocol(ProtocolType::Sixel, Some("nonsense"), false, false),
            ProtocolType::Sixel
        );
    }

    #[test]
    fn detection_is_kept_when_nothing_applies() {
        assert_eq!(
            choose_protocol(ProtocolType::Iterm2, None, false, false),
            ProtocolType::Iterm2
        );
    }

    /// `FontSize` does not implement `PartialEq`, so compare the fields.
    fn cell_size(s: &str) -> Option<(u16, u16)> {
        parse_cell_size(s).map(|f| (f.width, f.height))
    }

    #[test]
    fn parses_tmux_cell_size() {
        assert_eq!(cell_size("12x27\n"), Some((12, 27)));
        assert_eq!(cell_size(" 8x16 "), Some((8, 16)));
    }

    #[test]
    fn rejects_tmux_zeroes() {
        // tmux prints zeroes when the outer terminal never answered.
        assert_eq!(cell_size("0x0"), None);
        assert_eq!(cell_size("12x0"), None);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(cell_size(""), None);
        assert_eq!(cell_size("12"), None);
        assert_eq!(cell_size("axb"), None);
    }
}
