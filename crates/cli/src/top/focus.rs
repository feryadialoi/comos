//! Drawing `comos top` focused on one supervisor: the header, a card per worker of its subtree,
//! the subtree's activity and the line of keys.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::draw::{
    amber, bold, card, clock, columns, cut, dim, footer, header, line, mark, put, sight_in,
    state_text, style, usage_text, with_cwd,
};
use super::layout::{self, FOCUS_CARD_HEIGHT};
use super::request::{self, Seen, Sight};
use super::state::{App, NodeId, TaskRow, WorkerRow};
use crate::events::{self, fit, model_name, one_line};

/// Event lines the activity card asks for.
const ACTIVITY_LINES: usize = 10;
/// What a long list of names leaves of a model id at the least.
const MODEL_ROOM: usize = 8;
/// A task id's last characters tell tasks apart; its first ones are the time it was made.
const SHORT_ID: usize = 8;

type Pieces = Vec<(String, Style)>;

fn main_height(app: &App, width: u16) -> u16 {
    let inner = usize::from(width.saturating_sub(4));
    let cells = layout::focus_cells(&app.focus_depths(), inner);
    let rows = cells.last().map_or(0, |cell| cell.row + 1);
    u16::try_from(rows * FOCUS_CARD_HEIGHT + 2).unwrap_or(u16::MAX)
}

fn activity_height(app: &App) -> u16 {
    app.focus_activity().len().clamp(1, ACTIVITY_LINES) as u16 + 2
}

/// How tall the focused frame is when nothing has to be cut or scrolled.
pub fn natural_height(app: &App, width: u16) -> u16 {
    (layout::HEADER_HEIGHT + activity_height(app) + 1).saturating_add(main_height(app, width))
}

pub fn draw(buf: &mut Buffer, area: Rect, app: &App, now: i64, seen: &mut Seen) {
    let heights = layout::heights(
        area.height,
        main_height(app, area.width),
        false,
        activity_height(app),
    );
    let mut y = area.y;
    let mut next = |height: u16| {
        let part = Rect { y, height, ..area };
        y += height;
        part
    };
    header(buf, next(heights.header), app);
    workers_card(buf, next(heights.main), app, now, seen);
    activity_card(buf, next(heights.detail), app);
    footer(buf, next(heights.footer), app, now);
}

/// A card per focused worker, in rows, scrolled so the selected one shows.
fn workers_card(buf: &mut Buffer, area: Rect, app: &App, now: i64, seen: &mut Seen) {
    if area.height == 0 {
        return;
    }
    let workers = app.focus_cards();
    let inner = usize::from(area.width.saturating_sub(4));
    let cells = layout::focus_cells(&app.focus_depths(), inner);
    let selected = app.selected.as_ref().map(NodeId::name);
    let selected_row = workers
        .iter()
        .zip(&cells)
        .find(|((w, _), _)| selected == Some(w.name.as_str()))
        .map_or(0, |(_, cell)| cell.row);
    let rows = cells.last().map_or(0, |cell| cell.row + 1);
    let room = usize::from(area.height.saturating_sub(2));
    let fitting = (room / FOCUS_CARD_HEIGHT).max(1);
    let from = layout::pan(selected_row, 1, rows, fitting);
    let shown: Vec<usize> = (0..cells.len())
        .filter(|i| (from..from + fitting).contains(&cells[*i].row))
        .collect();
    // A card out of sight may be the one that waits, so say that there are more.
    let more = (shown.len() < cells.len())
        .then(|| match (shown.first(), shown.last()) {
            (Some(a), Some(b)) => format!("cards {}-{} of {}", a + 1, b + 1, cells.len()),
            _ => String::new(),
        })
        .map(|text| (text, dim()));
    let title = vec![("focus · a card per worker".to_owned(), bold())];
    let inside = card(buf, area, title, more, dim());
    for i in shown {
        let (worker, parent) = workers[i];
        let cell = &cells[i];
        let y = ((cell.row - from) * FOCUS_CARD_HEIGHT) as u16;
        let part = Rect {
            x: inside.x + cell.x as u16,
            y: inside.y + y,
            width: cell.width as u16,
            height: (FOCUS_CARD_HEIGHT as u16).min(inside.height.saturating_sub(y)),
        };
        // The branch lines end at the card, in the columns its indent leaves.
        let lead = columns(&cell.branch) as u16;
        for row in 0..part.height {
            let text = if row == 0 { &cell.branch } else { &cell.below };
            if lead > 0 {
                buf.set_string(part.x - lead, part.y + row, text, dim());
            }
        }
        // The indent says who spawned a card, so the title does only where it cannot.
        let parent = parent.filter(|_| !cell.whole);
        let is_selected = selected == Some(worker.name.as_str());
        seen.extend(worker_card(
            buf,
            part,
            app,
            worker,
            parent,
            is_selected,
            now,
        ));
        if worker.state == "exited" {
            buf.set_style(part, dim());
        }
    }
}

/// `<mark> <worker> · <model>`, and who spawned it when `parent` is given. The model gives way first, so both names
/// stay whole where they can.
fn card_title(worker: &WorkerRow, parent: Option<&str>, selected: bool, width: usize) -> Pieces {
    let (glyph, glyph_style) = mark(&worker.name);
    let lead = if selected { "› " } else { "" };
    let lead = format!("{lead}{glyph} ");
    let name = one_line(&worker.name);
    let under = parent.map_or_else(String::new, |p| format!(" · under {}", one_line(p)));
    // The border takes six columns of a title's row, and ` · ` three.
    let taken = columns(&lead) + columns(&name) + columns(&under) + 9;
    let model = model_name(worker.model.as_deref());
    let model = cut(&model, width.saturating_sub(taken).max(MODEL_ROOM));
    vec![
        (lead, glyph_style),
        (name, bold()),
        (format!(" · {model}"), dim()),
        (under, dim()),
    ]
}

fn worker_card(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    worker: &WorkerRow,
    parent: Option<&str>,
    selected: bool,
    now: i64,
) -> Option<(String, Sight)> {
    if area.height == 0 {
        return None;
    }
    let border = match (app.waits(&worker.name), selected) {
        (true, true) => amber().patch(bold()),
        (true, false) => amber(),
        (false, true) => Style::new().fg(ratatui::style::Color::Cyan).patch(bold()),
        (false, false) => dim(),
    };
    let title = card_title(worker, parent, selected, area.width.into());
    let inside = card(buf, area, title, None, border);
    let width = usize::from(inside.width);
    for (row, pieces) in card_lines(app, worker, width, now).into_iter().enumerate() {
        put(buf, inside, row as u16, &line(pieces, width));
    }
    // The held command is the second line, which a clipped card may not reach.
    let asked = app.approvals.iter().find(|a| a.worker == worker.name)?;
    (inside.height > 1).then(|| {
        let command = request::one_row(asked, Some(&worker.cwd));
        (asked.request_id.clone(), sight_in(&command, width))
    })
}

/// The four lines of a worker's card.
fn card_lines(app: &App, worker: &WorkerRow, width: usize, now: i64) -> [Pieces; 4] {
    let task = app.task_of(worker);
    let row = task
        .as_ref()
        .and_then(|id| app.tasks.iter().find(|t| t.id == *id));
    let state = state_text(app, &worker.name, now);
    let said = match &task {
        Some(id) => {
            let skip = id.chars().count().saturating_sub(SHORT_ID);
            let short: String = id.chars().skip(skip).collect();
            let prompt = row
                .and_then(|t| t.prompt.trim().lines().next())
                .unwrap_or("");
            format!("  task {short} {}", one_line(prompt))
        }
        None => "  no task yet".to_owned(),
    };
    // The total goes in only where the task's id still shows after it.
    let taken = columns(&state.text) + "  task ".len() + SHORT_ID;
    let total = state
        .total
        .filter(|t| taken + columns(t) <= width)
        .unwrap_or_default();
    let first = vec![
        (state.text, state.style),
        (total, dim()),
        (said, Style::new()),
    ];
    let [second, third] = match app.approvals.iter().find(|a| a.worker == worker.name) {
        // What it wants to do, and why that is yours to answer.
        Some(request) => {
            let why = match app.held.get(&request.request_id) {
                Some(why) => format!("held: {}", one_line(why)),
                None => "waiting on your approval".to_owned(),
            };
            [
                vec![(
                    request::one_row(request, Some(&worker.cwd)),
                    amber().patch(bold()),
                )],
                vec![(why, amber())],
            ]
        }
        None => [
            tool_line(app, worker, task.as_deref()),
            check_line(app, worker, row, width),
        ],
    };
    let branch = worker
        .branch
        .as_deref()
        .map_or_else(|| "no worktree".to_owned(), one_line);
    let mut fourth = vec![(usage_text(app, &worker.name), Style::new())];
    if let Some(tags) = app.limit_tags(worker) {
        fourth.push((format!(" · {tags}"), Style::new()));
    }
    fourth.push((format!(" · {branch}"), dim()));
    [first, second, third, fourth]
}

fn tool_line(app: &App, worker: &WorkerRow, task: Option<&str>) -> Pieces {
    let latest = task.and_then(|task| app.latest_tool(&worker.name, task));
    let call = match latest {
        Some(event) => {
            let data = with_cwd(event, Some(&worker.cwd));
            let (_, _, detail) = events::describe(&event.kind, &data);
            (one_line(&detail), Style::new())
        }
        None => ("no tool call yet".to_owned(), dim()),
    };
    vec![("now ".to_owned(), dim()), call]
}

/// The done check's command and how it last went. A long command gives way to the result.
fn check_line(app: &App, worker: &WorkerRow, task: Option<&TaskRow>, width: usize) -> Pieces {
    let Some((task, command)) = task.and_then(|t| Some((t, t.check.as_deref()?))) else {
        return vec![("no done check".to_owned(), dim())];
    };
    let last = app
        .history
        .get(&worker.name)
        .and_then(|h| h.check.as_ref())
        .filter(|(of, _)| *of == task.id);
    let (result, color) = match last {
        Some((_, Some(data))) => {
            let (badge, color, detail) = events::describe("check", data);
            let badge = badge.trim_start_matches("check ");
            (format!("{badge}: {}", one_line(&detail)), style(color))
        }
        Some((_, None)) => ("running".to_owned(), Style::new()),
        None => ("not run".to_owned(), dim()),
    };
    // `check ` and ` · ` take nine columns.
    let room = width.saturating_sub(9 + columns(&result)).max(width / 3);
    let (command, _, _) = fit(&one_line(command), room);
    vec![
        ("check ".to_owned(), dim()),
        (command, Style::new()),
        (" · ".to_owned(), dim()),
        (result, color),
    ]
}

/// The latest events of the focused workers, each as `comos events` writes it.
fn activity_card(buf: &mut Buffer, area: Rect, app: &App) {
    if area.height == 0 {
        return;
    }
    let title = vec![("activity · these workers only".to_owned(), bold())];
    let inside = card(buf, area, title, None, dim());
    let width = usize::from(inside.width);
    let activity = app.focus_activity();
    if activity.is_empty() {
        let text = line(vec![("nothing has happened yet".into(), dim())], width);
        put(buf, inside, 0, &text);
    }
    let skip = activity.len().saturating_sub(inside.height.into());
    for (row, event) in activity.into_iter().skip(skip).enumerate() {
        let worker = app.worker(&event.worker);
        let data = with_cwd(event, worker.map(|w| w.cwd.as_str()));
        let pieces = events::line_pieces(
            &clock(app, &event.at),
            &event.kind,
            &data,
            &event.worker,
            event.model.as_deref(),
        );
        let pieces = pieces.map(|(text, color)| (text, style(color))).to_vec();
        put(buf, inside, row as u16, &line(pieces, width));
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;
    use ratatui::style::{Color, Modifier};
    use serde_json::json;

    use super::*;
    use crate::top::draw::tests::{checking_scene, has, now, render, scene};
    use crate::top::draw::{self, text_of};
    use crate::top::state::tests::*;
    use crate::top::state::{Tree, Update};

    /// The draw tests' scene with a done check on the lead's task, its branch and tool calls,
    /// and a second supervisor with one worker.
    fn two_supervisors() -> App {
        let mut app = scene();
        app.workers[0].branch = Some("comos/claude.comos.w1".into());
        let mut workers = app.workers.clone();
        workers.push(running(
            worker("agy.site.w1", "claude.site.1", 3),
            "task-site-0003",
            "busy",
        ));
        let mut tasks = app.tasks.clone();
        tasks[0].check = Some("cargo test --workspace".into());
        let check = |seq, passed: bool, output: &str| {
            let mut check = event(
                seq,
                1000,
                "claude.comos.w1",
                "task-lead-0001",
                "check",
                json!({ "passed": passed, "output": output }),
            );
            // Recorded before the lead's model changed to the one its card shows.
            check.model = Some("claude-asked-5".into());
            check
        };
        let tool = |seq, secs, worker: &str, task: &str, command: &str| {
            let detail = json!({ "command": command }).to_string();
            let data = json!({ "name": "Bash", "detail": detail });
            let mut call = event(seq, secs, worker, task, "tool", data);
            call.model = Some("claude-sonnet-5-5".into());
            call
        };
        app.apply(
            Update {
                workers,
                limits: None,
                stats: None,
                peers: Vec::new(),
                approvals: app.approvals.clone(),
                tasks: Some(tasks),
                events: vec![check(20, false, "running 3 tests\n1 test failed")],
                tools: vec![
                    tool(11, 950, "claude.comos.w1", "task-lead-0001", "cargo build"),
                    tool(
                        21,
                        1100,
                        "claude.comos.w1",
                        "task-lead-0001",
                        "cargo clippy",
                    ),
                    tool(22, 1101, "agy.site.w1", "task-site-0003", "npm run deploy"),
                ],
                watched: None,
                asks: Vec::new(),
            },
            0,
        );
        app.selected = Some(NodeId::Worker("claude.comos.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        app
    }

    fn whole(app: &App, width: u16) -> String {
        render(app, width, draw::natural_height(app, width, now()))
    }

    #[test]
    fn focus_cards_time_each_state_and_show_the_task_total_where_it_fits() {
        let mut app = checking_scene();
        app.focus = Some("human".into());
        let wide = render(&app, 120, natural_height(&app, 120));
        has(&wide, "◐ checking 1m18s · task 19m  task ead-0001 Prompt");
        has(&wide, "⏸ waiting on you 5m00s · task 10m  task ext-0002");

        // No room for the total beside the task's id, so the total is what goes.
        let narrow = render(&app, 48, natural_height(&app, 48));
        has(&narrow, "⏸ waiting on you 5m00s  task ext-000");
        assert!(!narrow.contains("5m00s · task"), "{narrow}");
    }

    #[test]
    fn the_focused_frame_shows_one_subtree() {
        let app = two_supervisors();
        let frame = whole(&app, 100);
        has(&frame, "╭─ ComOS ─ mac ─ focus: • human · 1 of 2 ─");
        has(&frame, "[ ] switch · esc all ─╮");
        has(&frame, "3 workers live · 1 waiting on you · 45.0k tokens");
        has(&frame, "╭─ › ✻ claude.comos.w1 · claude-sonnet-5-5 ─");
        // The indent shows who spawned them, so the titles do not.
        has(&frame, "├─ ╭─ π pi.comos.w1 · claude-haiku-5-5 ─");
        has(&frame, "└─ ╭─ ◆ codex.comos.w1 · default ─");
        assert!(!frame.contains(" · under "), "{frame}");
        // The ids are shown by their last characters.
        has(
            &frame,
            "● busy 19m00s  task ead-0001 Prompt of task-lead-0001",
        );
        has(&frame, "now Bash cargo clippy");
        has(
            &frame,
            "check cargo test --workspace · failed: 1 test failed",
        );
        has(&frame, "40.0k · comos/claude.comos.w1");
        // pi's task ended, and neither a tool call nor a check came with it.
        has(&frame, "now no tool call yet");
        has(&frame, "no done check");
        has(&frame, "█  5.0k · no worktree");
        // The waiting card has the held command and the reason where those two lines were.
        let rows: Vec<&str> = frame.lines().collect();
        let waits = rows
            .iter()
            .position(|l| l.contains("⏸ waiting on you 5m00s · task 10m  task ext-0002"))
            .expect("codex's state");
        assert!(
            rows[waits + 1].contains("│ git push origin main "),
            "{frame}"
        );
        assert!(
            rows[waits + 2].contains("│ held: matched hold rule: git push "),
            "{frame}"
        );
        // Parents come before the workers they spawned.
        assert!(frame.find("✻ claude.comos.w1 ·") < frame.find("π pi.comos.w1 ·"));
        assert!(!frame.contains("agy"), "{frame}");
        assert!(!frame.contains("npm run deploy"), "{frame}");
        assert!(!frame.contains("wants to run"), "{frame}");
        assert!(!frame.contains("who supervises whom"), "{frame}");
        has(&frame, "╭─ activity · these workers only ─");
        // The lines of `comos events`: time, badge, mark, worker, model and detail.
        has(
            &frame,
            "10:18:20  tool          ✻ claude.comos.w1       claude-sonnet-5-5   Bash cargo clippy",
        );
        has(
            &frame,
            "10:16:40  check failed  ✻ claude.comos.w1       claude-asked-5      1 test fai",
        );
        has(&frame, "cancelled     π pi.comos.w1");
        assert!(!frame.contains("started "), "{frame}");
        has(&frame, "←↑↓→ move · a allow · d deny · n note");
        has(&frame, "[ ] switch · esc all · q");
        assert!(!frame.contains("f focus"), "{frame}");
    }

    #[test]
    fn switching_shows_the_other_subtree_and_esc_everything() {
        let mut app = two_supervisors();
        press(&mut app, KeyCode::Char(']'), 0);
        let frame = whole(&app, 100);
        has(&frame, "focus: ✻ claude.site.1 · unknown · 2 of 2");
        has(&frame, "1 workers live · 0 waiting on you · 0 tokens");
        has(&frame, "╭─ › ▲ agy.site.w1 · default ─");
        has(&frame, "now Bash npm run deploy");
        assert!(!frame.contains("comos.w1"), "{frame}");
        app.peer_models
            .insert("claude.site.1".into(), "claude-opus-5-5".into());
        let known = whole(&app, 100);
        has(&known, "focus: ✻ claude.site.1 · claude-opus-5-5 · 2 of 2");
        press(&mut app, KeyCode::Esc, 0);
        let frame = whole(&app, 100);
        has(&frame, "╭─ tree · who supervises whom ─");
        has(&frame, "4 workers live · 1 waiting on you");
        has(&frame, "f focus");
        assert!(!frame.contains("focus: "), "{frame}");
    }

    #[test]
    fn cards_share_a_row_only_where_there_is_room() {
        let app = two_supervisors();
        let titles_on_a_row = |width: u16| {
            let frame = whole(&app, width);
            assert!(frame.lines().all(|l| columns(l) <= width.into()), "{frame}");
            frame
                .lines()
                .map(|l| l.matches("╭─ ").count())
                .max()
                .unwrap_or(0)
        };
        // A worker with workers of its own and the ones under it each take a row.
        assert_eq!([80, 120, 160].map(titles_on_a_row), [1, 1, 1]);
        // Direct workers with none share one where there is room.
        let mut flat = two_supervisors();
        for w in &mut flat.workers {
            if w.name.ends_with(".comos.w1") {
                w.supervisor = "human".into();
            }
        }
        flat.tree = Tree::build(&flat.workers);
        let on_a_row = |width: u16| {
            let frame = whole(&flat, width);
            let rows = frame.lines().map(|l| l.matches("╭─ ").count());
            rows.max().unwrap_or(0)
        };
        assert_eq!([80, 120, 160].map(on_a_row), [1, 2, 2]);
        has(
            &whole(&app, 80),
            "c cancel · h handover  [ ] switch · esc all · q",
        );
    }

    #[test]
    fn a_short_screen_scrolls_to_the_selected_card_and_any_size_draws() {
        let mut app = two_supervisors();
        let top = render(&app, 80, 18);
        has(&top, "claude.comos.w1 · claude-sonnet-5-5");
        has(&top, "of 3 ─╮");
        assert!(!top.contains("◆ codex.comos.w1 ·"), "{top}");
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Down, 0);
        let bottom = render(&app, 80, 18);
        has(&bottom, "╭─ › ◆ codex.comos.w1");
        assert!(!bottom.contains("✻ claude.comos.w1 · claude-s"), "{bottom}");
        for width in [0, 1, 5, 12, 24, 40, 60, 103, 106] {
            for height in [0, 1, 4, 8, 14, 30] {
                render(&app, width, height);
            }
        }
    }

    /// human -> w1 -> w2 -> w3, as when each worker spawns the next, with `w4` under the first
    /// exited before `w5` was spawned there.
    fn chain() -> App {
        let mut gone = worker("claude.deep.w4", "claude.deep.w1", 3);
        gone.state = "exited".into();
        let mut app = app(
            vec![
                worker("claude.deep.w1", "human", 0),
                worker("claude.deep.w2", "claude.deep.w1", 1),
                worker("claude.deep.w3", "claude.deep.w2", 2),
                gone,
                worker("claude.deep.w5", "claude.deep.w1", 4),
            ],
            Vec::new(),
        );
        app.selected = Some(NodeId::Worker("claude.deep.w1".into()));
        press(&mut app, KeyCode::Char('f'), 0);
        app
    }

    /// The line of `frame` with the title of `name`'s card, and the column its corner is in.
    fn title_of(frame: &str, name: &str) -> (usize, usize) {
        let wanted = format!(" {name} · ");
        let (y, line) = frame
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("╭─ ") && l.contains(&wanted))
            .unwrap_or_else(|| panic!("no card of {name}:\n{frame}"));
        let before = &line[..line.find(&wanted).expect("title")];
        let corner = before.rfind('╭').expect("corner");
        (y, columns(&line[..corner]))
    }

    #[test]
    fn a_chain_of_workers_is_drawn_as_a_tree() {
        let app = chain();
        let names: Vec<&str> = app
            .focus_cards()
            .iter()
            .map(|(w, _)| w.name.as_str())
            .collect();
        // Depth first, and the exited one after its live sibling.
        let wanted = ["w1", "w2", "w3", "w5", "w4"].map(|w| format!("claude.deep.{w}"));
        assert_eq!(names, wanted);
        assert_eq!(app.focus_depths(), [0, 1, 2, 1, 1]);
        for width in [60, 100, 160] {
            let frame = whole(&app, width);
            assert!(frame.lines().all(|l| columns(l) <= width.into()), "{frame}");
            assert!(!frame.contains(" · under "), "{frame}");
            let at = wanted.each_ref().map(|name| title_of(&frame, name));
            // Each card is below the one before it, so none overlap, and a step in per depth.
            assert!(at.windows(2).all(|w| w[1].0 == w[0].0 + FOCUS_CARD_HEIGHT));
            let left = at[0].1;
            assert_eq!(
                at.map(|(_, x)| x),
                [0, 3, 6, 3, 3].map(|x| left + x),
                "{frame}"
            );
            let rows: Vec<&str> = frame.lines().collect();
            // The indent column of each of the cards' lines, from the first nested card on.
            let indent: Vec<String> = (at[1].0..at[4].0 + FOCUS_CARD_HEIGHT)
                .map(|y| rows[y].chars().skip(left).take(6).collect())
                .collect();
            let wanted = [
                ("├─ ╭─ ", "│  │ ", "│  ╰─"),
                ("│  └─ ", "│     ", "│     "),
                ("├─ ╭─ ", "│  │ ", "│  ╰─"),
                ("└─ ╭─ ", "   │ ", "   ╰─"),
            ];
            for (card, (first, middle, last)) in indent.chunks(FOCUS_CARD_HEIGHT).zip(wanted) {
                assert_eq!(card[0], first, "{frame}");
                assert!(card[1..5].iter().all(|l| l.starts_with(middle)), "{frame}");
                assert!(card[5].starts_with(last), "{frame}");
            }
        }
    }

    #[test]
    fn a_deep_card_scrolls_into_view_and_an_exited_one_is_dim() {
        let mut app = chain();
        press(&mut app, KeyCode::Down, 0);
        press(&mut app, KeyCode::Down, 0);
        let frame = render(&app, 60, 14);
        has(&frame, "│  └─ ╭─ › ✻ claude.deep.w3 ");
        has(&frame, "of 5 ─╮");
        assert!(!frame.contains("claude.deep.w1 · "), "{frame}");

        let mut terminal = Terminal::new(TestBackend::new(100, 60)).expect("terminal");
        terminal
            .draw(|f| {
                draw::draw(f, &app, now());
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let text = text_of(buf);
        let dimmed = |name: &str| {
            let (y, x) = title_of(&text, name);
            // The state on the card's first line, which only the card's dimming makes dim.
            let cell = &buf[(x as u16 + 2, y as u16 + 1)];
            cell.modifier.contains(Modifier::DIM)
        };
        assert!(dimmed("claude.deep.w4"), "{text}");
        assert!(!dimmed("claude.deep.w5"), "{text}");
    }

    #[test]
    fn the_waiting_lines_are_amber() {
        let app = two_supervisors();
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).expect("terminal");
        terminal
            .draw(|f| {
                draw::draw(f, &app, now());
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        for wanted in ["│ git push origin main", "│ held: matched"] {
            let (x, y) = text_of(buf)
                .lines()
                .enumerate()
                .find_map(|(y, l)| {
                    let at = l.find(wanted)?;
                    Some((columns(&l[..at]) as u16 + 2, y as u16))
                })
                .expect(wanted);
            assert_eq!(buf[(x, y)].fg, Color::Yellow, "{wanted}");
        }
    }
}
