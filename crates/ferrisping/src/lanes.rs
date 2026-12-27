//! The main view: one lane per host, its numbers on the left and a live latency
//! graph on the right. All graphs share one time axis, pinned above the lanes.
//! With many hosts the lanes get shorter, then compact: the numbers move to a
//! tooltip, so a dozen hosts fit on a laptop screen.

use std::cell::RefCell;
use std::net::IpAddr;

use eframe::egui::text::LayoutJob;
use eframe::egui::{
    self, Align, Align2, Button, CornerRadius, Frame, Id, Label, Layout, Pos2, Rect, Response, RichText, Sense, Stroke,
    Ui, UiBuilder, pos2, vec2,
};
use egui_plot::{
    AxisHints, GridInput, HPlacement, HoverPosition, Line, LineStyle, Plot, PlotPoint, PlotPoints, PlotTransform,
    Points, Span, Text, VLine,
};
use ferrisping_core::{Exit, History, Host, HostId, HostStatus, Networks, Outcome, State, WindowStats};

use crate::format::{self, Clock};
use crate::route_history::{self, RouteChange};
use crate::series;
use crate::theme::{self, Palette};

/// How far a lane's text reaches from the lane's left edge: as far as it goes, and in
/// the narrowest lane, with room for the name and two numbers.
const INFO_WIDTH: f32 = 300.0;
const INFO_MIN_WIDTH: f32 = 136.0;
/// The narrowest a graph gets, its scale included. A lane too narrow for its text and
/// this much graph takes the room from its text, which shows fewer numbers.
const GRAPH_MIN_WIDTH: f32 = 170.0;
/// Room between a lane's text and its graph, and right of the graph.
const GRAPH_GAP: f32 = 16.0;
const GRAPH_RIGHT: f32 = 10.0;
/// What a port's lane calls its loss, which counts refused connections too.
const FAILED: &str = "Failed";
/// A lane's numbers, in the order they show, and the room each takes. A lane too
/// narrow for all five leaves out Min first, then Max, whose peaks the graph shows,
/// then Jitter. The name's tooltip has all five.
const NUMBERS: [&str; 5] = ["Avg", "Min", "Max", "Jitter", "Loss"];
const LEFT_OUT_FIRST: [usize; 3] = [1, 2, 3];
const NUMBER_WIDTH: f32 = 40.0;
const NUMBER_GAP: f32 = 12.0;
/// How far a full lane's numbers are set in from its name.
const NUMBERS_INDENT: f32 = 18.0;
/// How long a host's way out stays highlighted after it switched.
const RECENT_SWITCH_SECS: f64 = 15.0 * 60.0;
/// The name on a change of route's line.
const ROUTE_NAME: &str = "new route";
const HEADER_HEIGHT: f32 = 30.0;
/// How many hosts must never have answered before the header offers to remove them.
/// Fewer are as quick to remove by themselves.
const SILENT_MIN: usize = 3;
/// The room for the header's title, and around the text of the button beside it.
const HEADER_TITLE_WIDTH: f32 = 48.0;
const HEADER_BUTTON_PADDING: egui::Vec2 = vec2(6.0, 2.0);
const MAX_LANE_HEIGHT: f32 = 170.0;
/// The shortest lane with room for the numbers.
const MIN_LANE_HEIGHT: f32 = 90.0;
/// The shortest compact lane. A dozen fit on a laptop screen: 1280 × 800 points,
/// less the taskbar and the title bar.
const MIN_COMPACT_HEIGHT: f32 = 46.0;
/// The height of a full lane's text, and of a compact lane's.
const FULL_TEXT_HEIGHT: f32 = 86.0;
const COMPACT_TEXT_HEIGHT: f32 = 39.0;
const Y_AXIS_WIDTH: f32 = 30.0;
/// The plot's minimum grid spacing in points. egui_plot passes the grid spacer
/// `base_step_size` = plot units per point × this, so the spacer divides it back out.
const GRID_MIN_SPACING: f32 = 8.0;
/// The jitter strip under a full lane's graph takes a fifth of the graph's room,
/// between these heights, with a gap above it.
const STRIP_MIN_HEIGHT: f32 = 18.0;
const STRIP_MAX_HEIGHT: f32 = 28.0;
const STRIP_GAP: f32 = 6.0;

/// The time range to draw this frame, and what to draw in it.
pub struct View {
    pub now: f64,
    /// Visible range. In live mode the graphs are set to it; otherwise the graphs
    /// keep the range the user dragged to, and this is last frame's copy of it.
    pub t0: f64,
    pub t1: f64,
    pub live: bool,
    /// Show jitter: in a strip under each full lane's graph, and in the graphs' hover text.
    pub jitter: bool,
    /// The stretch of time picked on a host's graph for its routes, shaded there.
    pub span: Option<(HostId, f64, f64)>,
}

/// A change the user asked for, applied after the state lock is released.
#[derive(Debug)]
pub enum LaneAction {
    Remove(HostId),
    /// Remove several hosts at once, which can be undone.
    RemoveAll(Vec<HostId>),
    Move(HostId, usize),
    Copy(String),
    TraceRoute(HostId),
    /// Give the host a name of the user's choosing.
    Rename(HostId),
    /// Give a network (by AS number) a name of the user's choosing.
    RenameNetwork(u32),
    /// Open the host's Alerts dialog.
    Alerts(HostId),
    /// Show the routes the host's traffic took between these times.
    Routes(HostId, f64, f64),
}

/// A switch to another way out, ready to draw on a graph.
struct Switch {
    at: f64,
    to: String,
    from: String,
}

#[derive(Default)]
pub struct LanesOutput {
    pub actions: Vec<LaneAction>,
    /// The user dragged or zoomed a graph, so stop following the live edge.
    pub left_live: bool,
    /// The user double-clicked a graph to jump back to live.
    pub go_live: bool,
    /// The visible time range after this frame's interaction.
    pub bounds: Option<(f64, f64)>,
}

/// The lanes' height with every lane at full height, which is as tall as they get.
pub fn natural_height(count: usize) -> f32 {
    HEADER_HEIGHT + count as f32 * MAX_LANE_HEIGHT + 2.0
}

/// The hosts that never answered, which a subnet has plenty of.
pub fn never_answered(hosts: &[Host]) -> Vec<HostId> {
    hosts.iter().filter(|h| h.never_answered()).map(|h| h.id).collect()
}

/// The /24 a host is in, by the IPv4 address it's pinged at. That's the biggest subnet
/// the add box takes.
fn subnet(host: &Host) -> Option<[u8; 3]> {
    match host.addr? {
        IpAddr::V4(addr) => {
            let [a, b, c, _] = addr.octets();
            Some([a, b, c])
        }
        IpAddr::V6(_) => None,
    }
}

/// What a lane has room to show.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LaneStyle {
    /// Name, status, and the numbers for the visible time range.
    Full,
    /// Name and status, with the numbers in the name's tooltip.
    Compact,
}

/// Each lane's height and style when `count` lanes share `room`, the height of
/// their card. Lanes shrink to fit, then go compact, and past that the list scrolls.
fn lane_size(room: f32, count: usize) -> (f32, LaneStyle) {
    let share = ((room - HEADER_HEIGHT - 2.0) / count.max(1) as f32).floor();
    if share >= MIN_LANE_HEIGHT {
        (share.min(MAX_LANE_HEIGHT), LaneStyle::Full)
    } else {
        (share.max(MIN_COMPACT_HEIGHT), LaneStyle::Compact)
    }
}

/// How far the text reaches from the left edge of a lane `width` wide. In a narrow
/// lane the text gives up room before the graph does.
fn info_width(width: f32) -> f32 {
    (width - GRAPH_GAP - GRAPH_RIGHT - GRAPH_MIN_WIDTH).clamp(INFO_MIN_WIDTH, INFO_WIDTH)
}

/// How many of a lane's numbers fit side by side in `room`, two at the least.
fn numbers_that_fit(room: f32) -> usize {
    let fit = (room + NUMBER_GAP) / (NUMBER_WIDTH + NUMBER_GAP);
    (fit.floor() as usize).clamp(2, NUMBERS.len())
}

pub fn show(ui: &mut Ui, state: &State, view: &View, clock: &Clock, p: &'static Palette) -> LanesOutput {
    let mut out = LanesOutput::default();
    let count = state.hosts.len();
    let (lane_height, style) = lane_size(ui.available_height(), count);

    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(10))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let (header, _) = ui.allocate_exact_size(vec2(ui.available_width(), HEADER_HEIGHT), Sense::hover());
            let mut axis: Option<PlotTransform> = None;
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                for index in 0..count {
                    let transform = lane(ui, state, index, lane_height, style, view, clock, p, &mut out);
                    axis = axis.or(transform);
                }
            });
            if let Some(transform) = &axis {
                let bounds = transform.bounds();
                out.bounds = Some((bounds.min()[0], bounds.max()[0]));
            }
            // Last, so that the lanes' own ids are the same with the button and without.
            let title = !remove_silent(ui, header, &state.hosts, p, &mut out);
            paint_header(ui, header, title, axis.as_ref(), clock, p);
        });
    out
}

/// Once several hosts have never answered, a button in the header that removes them.
/// Returns whether it took the place of the column's title, as it does in a narrow window.
fn remove_silent(ui: &mut Ui, header: Rect, hosts: &[Host], p: &Palette, out: &mut LanesOutput) -> bool {
    let silent = never_answered(hosts);
    if silent.len() < SILENT_MIN {
        return false;
    }
    let left = header.left() + 26.0;
    let right = header.left() + info_width(header.width());
    let font = theme::font(12.0);
    let long = format!("Remove {} that never answered", silent.len());
    let width = |text: &str| {
        let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), p.text);
        galley.size().x + 2.0 * HEADER_BUTTON_PADDING.x
    };
    let beside_title = left + HEADER_TITLE_WIDTH + width(&long) <= right;
    let (rect, layout, text) = if beside_title {
        let rect = Rect::from_x_y_ranges(left..=right, header.y_range());
        (rect, Layout::right_to_left(Align::Center), long)
    } else {
        // The gap before the graphs is free up here.
        let rect = Rect::from_x_y_ranges(left..=right + GRAPH_GAP, header.y_range());
        let text = format!("Remove {} silent", silent.len());
        (rect, Layout::left_to_right(Align::Center), text)
    };
    let mut ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
    ui.spacing_mut().button_padding = HEADER_BUTTON_PADDING;
    ui.spacing_mut().interact_size.y = 0.0;
    let button = Button::new(RichText::new(text).font(font).color(p.text_secondary));
    if ui
        .add(button)
        .on_hover_text(
            "Stop watching the hosts that have never replied. A host that answered before and is \
             down now stays, and so does one that refused a connection.",
        )
        .clicked()
    {
        out.actions.push(LaneAction::RemoveAll(silent));
    }
    !beside_title
}

#[allow(clippy::too_many_arguments)]
fn lane(
    ui: &mut Ui,
    state: &State,
    index: usize,
    height: f32,
    style: LaneStyle,
    view: &View,
    clock: &Clock,
    p: &'static Palette,
    out: &mut LanesOutput,
) -> Option<PlotTransform> {
    let (host, networks) = (&state.hosts[index], &state.networks);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let painter = ui.painter().clone();
    if index > 0 {
        painter.hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0, p.border));
    }
    let inset = (height * 0.15).clamp(6.0, 14.0);
    let stripe = Rect::from_min_max(
        pos2(rect.left() + 10.0, rect.top() + inset),
        pos2(rect.left() + 13.0, rect.bottom() - inset),
    );
    painter.rect_filled(stripe, CornerRadius::same(2), theme::status_color(p, host.status));

    // Short lanes bring their text and graph closer to the edges. The graph keeps
    // room for its scale's labels, which stand half out of it.
    let (text_top, graph_inset) = match style {
        LaneStyle::Full => ((height - FULL_TEXT_HEIGHT).clamp(4.0, 10.0), 9.0),
        LaneStyle::Compact => (((height - COMPACT_TEXT_HEIGHT) / 2.0).clamp(3.0, 10.0), 8.0),
    };
    let info_width = info_width(rect.width());
    let info_rect = Rect::from_min_max(
        pos2(rect.left() + 26.0, rect.top() + text_top),
        pos2(rect.left() + info_width, rect.bottom() - 8.0),
    );
    let plot_rect = Rect::from_min_max(
        pos2(rect.left() + info_width + GRAPH_GAP, rect.top() + graph_inset),
        pos2(rect.right() - GRAPH_RIGHT, rect.bottom() - graph_inset),
    );

    let hovered = ui.rect_contains_pointer(rect);
    let stats = host.history.stats(view.t0, view.t1.min(view.now));
    info(
        ui, info_rect, host, networks, &stats, style, view.now, hovered, clock, p, out,
    );
    let interval = state.interval_of(host).as_secs_f64();
    let plot = graph(ui, plot_rect, host, networks, style, view, interval, clock, p, out);
    lane_menu(&response, state, index, out);
    if let Some(plot) = &plot {
        lane_menu(&plot.0, state, index, out);
    }
    plot.map(|(_, transform)| transform)
}

#[allow(clippy::too_many_arguments)]
fn info(
    ui: &mut Ui,
    rect: Rect,
    host: &Host,
    networks: &Networks,
    stats: &WindowStats,
    style: LaneStyle,
    now: f64,
    hovered: bool,
    clock: &Clock,
    p: &Palette,
    out: &mut LanesOutput,
) {
    let compact = style == LaneStyle::Compact;
    let mut ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)));
    // Tight rows: the lane is short and the graph next to it carries the detail.
    ui.spacing_mut().item_spacing = vec2(6.0, if compact { 1.0 } else { 2.0 });
    ui.spacing_mut().interact_size.y = 16.0;
    // Plain text, so a right-click anywhere on the lane opens its menu instead of
    // being taken by a text selection.
    ui.style_mut().interaction.selectable_labels = false;
    // A narrow lane has room for some of the numbers, a compact one for none.
    let shown = if compact {
        0
    } else {
        numbers_that_fit(rect.width() - NUMBERS_INDENT)
    };

    // Name and address, with the latest round trip on the right, far enough off that
    // the two numbers don't run together. When the lane has no room for all the
    // other numbers, the name's tooltip has them.
    let (name_size, ms_size) = if compact { (14.0, 15.0) } else { (15.0, 19.0) };
    egui::Sides::new()
        .height(if compact { 20.0 } else { 24.0 })
        .spacing(16.0)
        .shrink_left()
        .truncate()
        .show(
            &mut ui,
            |ui| {
                let (icon, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                theme::paint_status_icon(ui.painter(), icon.center(), 11.0, host.status, p);
                let name = name_and_address(ui, host, name_size, p);
                if shown < NUMBERS.len() {
                    name.on_hover_ui(|ui| {
                        ui.label(full_name(host));
                        ui.add_space(4.0);
                        numbers(ui, ("numbers-tooltip", host.id.0), host, stats, NUMBERS.len(), p);
                    });
                } else {
                    name.on_hover_text(full_name(host));
                }
            },
            |ui| {
                let latest = host.history.last_finished().and_then(|s| s.rtt_ms());
                match latest {
                    Some(ms) => {
                        ui.label(RichText::new("ms").size(12.0).color(p.text_muted));
                        ui.label(
                            RichText::new(format::ms(ms))
                                .font(theme::font_semibold(ms_size))
                                .color(p.text),
                        );
                    }
                    None => {
                        ui.label(
                            RichText::new("—")
                                .font(theme::font_semibold(ms_size))
                                .color(p.text_muted),
                        );
                    }
                }
            },
        );

    // Status and the network the traffic leaves through, with buttons while the
    // pointer is over the lane.
    egui::Sides::new().height(18.0).shrink_left().truncate().show(
        &mut ui,
        |ui| {
            ui.add_space(18.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            let line = |text: String| RichText::new(text).size(13.0).color(p.text_secondary);
            ui.add(Label::new(line(status_text(host, now))).truncate());
            if let Some(exit) = &host.exit {
                ui.add(Label::new(line("  ·  ".into())));
                exit_label(ui, host, exit, networks, now, clock, p);
            }
        },
        |ui| {
            if hovered {
                // No taller than the row, or showing them would push the numbers
                // below down, over the lane's edge when lanes are short.
                ui.spacing_mut().button_padding.y = 0.0;
                let remove = Button::new(
                    RichText::new(theme::icon(theme::ICON_CLOSE, "×"))
                        .size(11.0)
                        .color(p.text_muted),
                )
                .frame_when_inactive(false)
                .min_size(vec2(22.0, 18.0));
                if ui
                    .add(remove)
                    .on_hover_text("Stop watching this host")
                    .accessible_name(format!("Remove {}", host.name()))
                    .clicked()
                {
                    out.actions.push(LaneAction::Remove(host.id));
                }
                if host.addr.is_some() {
                    let route = Button::new(RichText::new("Route").size(12.5).color(p.text_secondary))
                        .frame_when_inactive(false)
                        .min_size(vec2(0.0, 18.0));
                    if ui
                        .add(route)
                        .on_hover_text("Trace the route to this host, hop by hop")
                        .accessible_name(format!("Trace route to {}", host.name()))
                        .clicked()
                    {
                        out.actions.push(LaneAction::TraceRoute(host.id));
                    }
                }
            }
        },
    );

    if !compact {
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            ui.add_space(NUMBERS_INDENT);
            numbers(ui, ("stats", host.id.0, shown), host, stats, shown, p);
        });
    }
}

/// Average, best, worst, jitter and loss over the visible time range, or the
/// `shown` of them that stay when there's no room for all five.
fn numbers(ui: &mut Ui, id: impl egui::AsIdSalt, host: &Host, stats: &WindowStats, shown: usize, p: &Palette) {
    let dash = || "—".to_string();
    let values = [
        stats.avg_ms.map(format::ms).unwrap_or_else(dash),
        stats.min_ms.map(format::ms).unwrap_or_else(dash),
        stats.max_ms.map(format::ms).unwrap_or_else(dash),
        stats.jitter_ms.map(format::ms).unwrap_or_else(dash),
        stats.loss_pct().map(format::percent).unwrap_or_else(dash),
    ];
    let left_out = &LEFT_OUT_FIRST[..NUMBERS.len().saturating_sub(shown).min(LEFT_OUT_FIRST.len())];
    let columns: Vec<usize> = (0..NUMBERS.len()).filter(|i| !left_out.contains(i)).collect();
    egui::Grid::new(id)
        .num_columns(columns.len())
        .min_col_width(NUMBER_WIDTH)
        .min_row_height(15.0)
        .spacing(vec2(NUMBER_GAP, 0.0))
        .show(ui, |ui| {
            for &i in &columns {
                let name = match NUMBERS[i] {
                    "Loss" if host.spec.port.is_some() => FAILED,
                    name => name,
                };
                ui.label(RichText::new(name).size(11.5).color(p.text_muted));
            }
            ui.end_row();
            for &i in &columns {
                ui.label(RichText::new(&values[i]).size(13.5).color(p.text_secondary));
            }
            ui.end_row();
        });
}

/// The host's name, and its address beside it in muted text when that's something
/// else. The name is cut short to fit the address, which shows whole or not at all:
/// a cut-off address says nothing, and the name's tooltip has it anyway.
fn name_and_address(ui: &mut Ui, host: &Host, size: f32, p: &Palette) -> Response {
    let name = RichText::new(host.name())
        .font(theme::font_semibold(size))
        .color(p.text);
    let address = host.address();
    if address == host.name() {
        return ui.add(Label::new(name).truncate());
    }
    let address = egui::WidgetText::from(RichText::new(address).size(13.0).color(p.text_muted)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let room = ui.available_width() - ui.spacing().item_spacing.x - address.size().x;
    let cut = egui::WidgetText::from(name.clone()).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        room.max(0.0),
        egui::FontSelection::Default,
    );
    if cut.elided && room < theme::NAME_MIN_WIDTH {
        return ui.add(Label::new(name).truncate());
    }
    let name = ui.add(Label::new(cut));
    name.union(ui.add(Label::new(address)))
}

fn full_name(host: &Host) -> String {
    let mut text = host.spec.target().into_owned();
    if let Some(label) = &host.spec.label {
        text = format!("{label}\n{text}");
    }
    if let Some(addr) = host.addr.filter(|a| a.to_string() != host.spec.host) {
        text.push_str(&format!(" ({addr})"));
    }
    text
}

/// "via Lumen": the network the host's traffic leaves through, highlighted for a
/// while after a switch, with the details on hover.
fn exit_label(ui: &mut Ui, host: &Host, exit: &Exit, networks: &Networks, now: f64, clock: &Clock, p: &Palette) {
    let name = networks.name(exit.asn);
    // The switch that led here, if FerrisPing saw one.
    let switch = host.exit_changes.last().filter(|change| change.at == exit.since);
    let recent = switch.is_some() && now - exit.since < RECENT_SWITCH_SECS;
    let color = if recent { p.accent } else { p.text_secondary };
    let text = RichText::new(format!("via {name}")).size(13.0).color(color);
    ui.add(Label::new(text).truncate()).on_hover_ui(|ui| {
        ui.label(
            RichText::new(format!("Traffic leaves through {name}"))
                .font(theme::font_semibold(14.0))
                .color(p.text),
        );
        ui.label(match networks.info(exit.asn) {
            Some(info) => format!("AS{}  ·  {}", exit.asn, info.registered),
            None => format!("AS{}", exit.asn),
        });
        let hops = if exit.hop == 1 {
            "1 hop".to_string()
        } else {
            format!("{} hops", exit.hop)
        };
        ui.label(format!("Its first router on the way is {}, {hops} out.", exit.router));
        ui.label(match switch {
            Some(change) => format!(
                "Switched from {} at {}.",
                networks.name(change.from),
                clock.time(change.at)
            ),
            None => format!("Seen leaving this way since {}.", clock.time(exit.since)),
        });
        ui.label(
            RichText::new(format!(
                "It's the first public network on the route: usually, but not always, the ISP this \
                 traffic goes out through. Checked every {}, and every {} while the host is down. \
                 Shift+drag across the graph to see the routes the traffic took at the time. Right-click \
                 the lane to rename this network.",
                format::interval(ferrisping_core::EXIT_CHECK_EVERY),
                format::interval(ferrisping_core::EXIT_DOWN_CHECK_EVERY)
            ))
            .color(p.text_muted),
        );
    });
}

fn status_text(host: &Host, now: f64) -> String {
    let since = format::duration(now - host.status_since);
    let port = host.spec.port.is_some();
    match host.status {
        HostStatus::Resolving => "Looking up address".into(),
        HostStatus::ResolveFailed => "Can't resolve".into(),
        HostStatus::Waiting => "Waiting for a reply".into(),
        HostStatus::Up if port => format!("Open {since}"),
        HostStatus::Up => format!("Up {since}"),
        HostStatus::Refused => format!("Refused {since}"),
        HostStatus::Down => format!("Down {since}"),
    }
}

/// The latency graph, and the jitter strip under it while that's on. Returns their
/// response and the graph's screen transform.
#[allow(clippy::too_many_arguments)]
fn graph(
    ui: &mut Ui,
    rect: Rect,
    host: &Host,
    networks: &Networks,
    style: LaneStyle,
    view: &View,
    interval: f64,
    clock: &Clock,
    p: &'static Palette,
    out: &mut LanesOutput,
) -> Option<(Response, PlotTransform)> {
    // A full lane's graph gives the bottom of its room to the jitter strip, so lanes
    // keep their height and go compact at the same count. A compact lane's graph is
    // too short to share.
    let strip = view.jitter && style == LaneStyle::Full;
    let (rect, strip_rect) = if strip {
        let height = (rect.height() * 0.2).round().clamp(STRIP_MIN_HEIGHT, STRIP_MAX_HEIGHT);
        let top = rect.bottom() - height;
        let graph = Rect::from_min_max(rect.min, pos2(rect.right(), top - STRIP_GAP));
        (graph, Some(Rect::from_min_max(pos2(rect.left(), top), rect.max)))
    } else {
        (rect, None)
    };
    let mut plot_ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)));
    let history: &History = &host.history;
    let points_wide = (rect.width() - Y_AXIS_WIDTH).max(50.0);
    let secs_per_point = (view.t1 - view.t0) / points_wide as f64;
    let (live, t0, t1) = (view.live, view.t0, view.t1);
    let name = host.name().to_string();
    let link = Id::unique("ferrisping-lanes");
    let switches: Vec<Switch> = host
        .exit_changes
        .iter()
        .map(|change| Switch {
            at: change.at,
            to: networks.name(change.to),
            from: networks.name(change.from),
        })
        .collect();
    let switches = &switches;
    let route_changes = route_history::changes(host);
    let route_changes = &route_changes;
    // Shift+drag picks a stretch of time, to see the routes the traffic took then.
    // Meanwhile the graphs stay put.
    let pick_id = Id::unique(("pick-routes", host.id.0));
    let picking: Option<(f64, f64)> = ui.data(|d| d.get_temp(pick_id));
    let shift = ui.input(|i| i.modifiers.shift);
    let pan = !shift && picking.is_none();
    let picked = picking.or_else(|| view.span.filter(|&(id, ..)| id == host.id).map(|(_, a, b)| (a, b)));
    let jitter = view.jitter;
    // The jitter line as built with the graph, for the strip to draw and for the
    // hover text, which egui_plot asks for once the lines are in.
    let drawn_jitter = RefCell::new(Vec::new());
    let drawn_jitter = &drawn_jitter;
    let hover = move |pos: &HoverPosition<'_>| {
        hover_text(
            pos,
            history,
            &drawn_jitter.borrow(),
            switches,
            route_changes,
            clock,
            interval,
            secs_per_point,
        )
    };
    // A compact lane's graph is too short for a label half way up: egui_plot hides
    // labels that crowd together, all of them, and the graph would have no scale.
    let steps = match style {
        LaneStyle::Full => 2,
        LaneStyle::Compact => 1,
    };

    let plot = timeline_plot(("lane", host.id.0), rect, link, clock, p)
        .show_axes([false, true])
        .y_grid_spacer(move |input: GridInput| series::latency_marks(input.bounds.1, steps))
        // Latency scale on the right, next to the newest samples.
        .custom_y_axes(vec![
            AxisHints::new_y()
                .formatter(|mark, _| series::latency_tick(mark.value))
                .min_thickness(Y_AXIS_WIDTH)
                .placement(HPlacement::Right)
                .tick_label_color(p.text_muted)
                .tick_label_font(theme::font(11.5)),
        ])
        .label_formatter(hover)
        .allow_drag([pan, false]);

    let line_color = p.accent;
    let pick_fill = p.accent.gamma_multiply(0.14);
    let loss_fill = p.critical.gamma_multiply(0.32);
    let refused_fill = p.warning.gamma_multiply(0.32);
    let marker = p.text_secondary;
    let response = plot.show(&mut plot_ui, move |pui| {
        if live {
            pui.set_plot_bounds_x(t0..=t1);
        }
        let (lo, hi) = if live {
            (t0, t1)
        } else {
            let bounds = pui.plot_bounds();
            (bounds.min()[0], bounds.max()[0])
        };
        let series = series::build(history, lo, hi, points_wide as usize, interval, jitter);
        let top = series::latency_top(series.max_ms);
        pui.set_plot_bounds_y(0.0..=top);
        // The stretch of time picked for its routes, or being picked.
        if let Some((a, b)) = picked {
            pui.span(Span::new("", a.min(b)..=a.max(b)).fill(pick_fill));
        }
        // A marker's name goes at the top, right of its line, or on its left close to
        // the right edge. Widths are a generous guess, in points.
        let secs_per_pt = (hi - lo).max(1e-9) / points_wide as f64;
        let name_width = |name: &str| name.chars().count() as f64 * 6.5 + 12.0;
        let beside = |at: f64, name: &str| {
            if (hi - at) / secs_per_pt > name_width(name) {
                (Align2::LEFT_TOP, format!(" {name}"))
            } else {
                (Align2::RIGHT_TOP, format!("{name} "))
            }
        };
        // A switch to another network: a dashed line where it happened, named.
        for (i, switch) in switches.iter().enumerate().filter(|(_, s)| (lo..=hi).contains(&s.at)) {
            pui.vline(
                VLine::new("", switch.at)
                    .id(("switch", i))
                    .color(marker)
                    .width(1.0)
                    .style(LineStyle::dashed_dense())
                    .allow_hover(false),
            );
            let (anchor, text) = beside(switch.at, &format!("to {}", switch.to));
            pui.text(
                Text::new("", PlotPoint::new(switch.at, top), RichText::new(text).size(11.5))
                    .id(("switch-name", i))
                    .anchor(anchor)
                    .color(marker)
                    .allow_hover(false),
            );
        }
        // A change of route within the network: a dotted line, named where that
        // doesn't crowd another name.
        let room = name_width(ROUTE_NAME) * secs_per_pt;
        let mut clear_from = f64::NEG_INFINITY;
        for (i, change) in route_changes
            .iter()
            .enumerate()
            .filter(|(_, c)| (lo..=hi).contains(&c.at))
        {
            pui.vline(
                VLine::new("", change.at)
                    .id(("route", i))
                    .color(marker)
                    .width(1.0)
                    .style(LineStyle::dotted_dense())
                    .allow_hover(false),
            );
            if change.at < clear_from || switches.iter().any(|s| (s.at - change.at).abs() < room * 2.0) {
                continue;
            }
            clear_from = change.at + room;
            let (anchor, text) = beside(change.at, ROUTE_NAME);
            pui.text(
                Text::new("", PlotPoint::new(change.at, top), RichText::new(text).size(11.5))
                    .id(("route-name", i))
                    .anchor(anchor)
                    .color(marker)
                    .allow_hover(false),
            );
        }
        for (bands, fill) in [(series.losses, loss_fill), (series.refusals, refused_fill)] {
            for (start, end) in bands {
                pui.span(Span::new("", start..=end).fill(fill));
            }
        }
        for (i, run) in series.runs.into_iter().enumerate() {
            if run.len() == 1 {
                pui.points(
                    Points::new(name.clone(), PlotPoints::from(run))
                        .id(("dot", i))
                        .radius(1.5)
                        .color(line_color),
                );
            } else {
                pui.line(
                    Line::new(name.clone(), PlotPoints::from(run))
                        .id(("run", i))
                        .color(line_color)
                        .width(1.75)
                        .fill(0.0)
                        .fill_alpha(0.12),
                );
            }
        }
        *drawn_jitter.borrow_mut() = series.jitter;
    });

    if history.last_finished().is_none() {
        let error = host.resolve_error.as_deref().unwrap_or("Can't resolve this name");
        let wordings: &[&str] = match host.status {
            HostStatus::Resolving => &["Looking up the address…", "Looking up…"],
            HostStatus::ResolveFailed => std::slice::from_ref(&error),
            _ => &["Waiting for the first reply…", "Waiting…"],
        };
        placeholder(&mut plot_ui, *response.transform.frame(), wordings, p);
    }

    let mut r = response.response;
    if let Some(strip_rect) = strip_rect {
        // As wide as the graph's plot area, so a moment sits at the same x in both.
        let rect = Rect::from_x_y_ranges(response.transform.frame().x_range(), strip_rect.y_range());
        let plot = timeline_plot(("jitter", host.id.0), rect, link, clock, p)
            .label_formatter(hover)
            .allow_drag([pan, false]);
        r = r.union(jitter_strip(
            ui,
            rect,
            plot,
            &response.transform,
            &drawn_jitter.borrow(),
            view,
            p,
        ));
    }
    let picking = pick_routes(
        ui,
        &r,
        &response.transform,
        pick_id,
        picking,
        shift,
        host.id,
        secs_per_point,
        out,
    );
    if (r.dragged() && !picking) || (r.hovered() && ui.input(|i| i.zoom_delta() != 1.0)) {
        out.left_live = true;
    }
    if r.double_clicked() {
        out.go_live = true;
    }
    Some((r, response.transform))
}

/// Shift+drag across a graph picks a stretch of time, to see the routes the host's
/// traffic took then: kept under `id` while the drag lasts, and asked for when it
/// ends. Returns whether the graph is being dragged for that.
#[allow(clippy::too_many_arguments)]
fn pick_routes(
    ui: &Ui,
    r: &Response,
    transform: &PlotTransform,
    id: Id,
    picking: Option<(f64, f64)>,
    shift: bool,
    host: HostId,
    secs_per_point: f64,
    out: &mut LanesOutput,
) -> bool {
    let at = |pos: Pos2| transform.value_from_position(pos).x;
    let pointer = ui.input(|i| i.pointer.latest_pos()).map(at);
    match picking {
        None if shift && r.drag_started() => {
            let start = ui.input(|i| i.pointer.press_origin()).map(at).or(pointer);
            if let Some(start) = start {
                ui.data_mut(|d| d.insert_temp(id, (start, pointer.unwrap_or(start))));
            }
            true
        }
        None => false,
        Some((start, end)) => {
            let end = pointer.unwrap_or(end);
            if r.dragged() {
                ui.data_mut(|d| d.insert_temp(id, (start, end)));
            } else {
                ui.data_mut(|d| d.remove::<(f64, f64)>(id));
                // Wide enough to be meant, rather than a twitch of the hand.
                if (end - start).abs() >= secs_per_point * 4.0 {
                    out.actions
                        .push(LaneAction::Routes(host, start.min(end), start.max(end)));
                }
            }
            true
        }
    }
}

/// What a graph says until its first reply, in the middle of `frame`, the graph less
/// its scale. It stays inside: the first of `wordings` that fits on a line, or else
/// the last, wrapped onto as many lines as there's room for and cut short after that.
///
/// `ui` is the graph's own, with nothing after it. These words come and go, and a
/// child Ui moves its parent's automatic Ids on, so in the lanes' Ui they'd change
/// the Ids of every lane below and close a menu open on one.
fn placeholder(ui: &mut Ui, frame: Rect, wordings: &[&str], p: &Palette) {
    let font = theme::font(13.0);
    let line_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
    let room = frame.shrink2(vec2(6.0, 0.0));
    let layout = |text: &str, rows: usize| {
        let mut job = LayoutJob::simple(text.to_string(), font.clone(), p.text_muted, room.width().max(0.0));
        job.halign = Align::Center;
        job.wrap.max_rows = rows;
        // Cut short on one line, the text runs up to the "…" rather than stopping at a word.
        job.wrap.break_anywhere = rows == 1;
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };
    let last = wordings.last().copied().unwrap_or_default();
    let galley = wordings
        .iter()
        .map(|text| layout(text, 1))
        .find(|galley| !galley.elided)
        .unwrap_or_else(|| layout(last, ((room.height() / line_height) as usize).max(1)));
    let rect = Rect::from_center_size(frame.center(), galley.size());
    let mut ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Center)));
    ui.set_clip_rect(frame.intersect(ui.clip_rect()));
    ui.add(Label::new(galley).selectable(false));
}

/// A plot on the lanes' shared time axis. Dragging and zooming move it in time
/// only, and its range and cursor stay in step with every other lane's.
fn timeline_plot<'a>(id: impl egui::AsIdSalt, rect: Rect, link: Id, clock: &Clock, p: &Palette) -> Plot<'a> {
    let clock = clock.clone();
    Plot::new(id)
        .width(rect.width())
        .height(rect.height())
        .show_background(false)
        .show_grid([true, true])
        .grid_color(p.grid)
        .grid_spacing(GRID_MIN_SPACING..=300.0)
        .x_grid_spacer(move |input: GridInput| {
            let secs_per_point = input.base_step_size / GRID_MIN_SPACING as f64;
            series::time_marks(input.bounds.0, input.bounds.1, secs_per_point, |t| {
                clock.utc_offset_secs(t)
            })
        })
        .link_axis(link, [true, false])
        .link_cursor(link, [true, false])
        .show_x(true)
        .show_y(false)
        .cursor_color(p.text_muted)
        .allow_scroll(false)
        .allow_zoom([true, false])
        .allow_drag([true, false])
        .allow_axis_zoom_drag(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .set_margin_fraction(vec2(0.0, 0.0))
}

/// Jitter's own strip under a full lane's graph: the jitter line on a scale of its
/// own, named in the corner with that scale.
fn jitter_strip(
    ui: &mut Ui,
    rect: Rect,
    plot: Plot<'_>,
    graph: &PlotTransform,
    jitter: &[Vec<[f64; 2]>],
    view: &View,
    p: &Palette,
) -> Response {
    let bounds = graph.bounds();
    let top = series::latency_top(series::jitter_max(jitter, bounds.min()[0], bounds.max()[0]));
    let (live, t0, t1) = (view.live, view.t0, view.t1);
    let color = p.jitter;
    let mut strip_ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)));
    let response = plot
        .show_axes([false, false])
        .y_grid_spacer(|input: GridInput| series::latency_marks(input.bounds.1, 1))
        .show(&mut strip_ui, |pui| {
            if live {
                pui.set_plot_bounds_x(t0..=t1);
            }
            pui.set_plot_bounds_y(0.0..=top);
            for (i, run) in jitter.iter().enumerate() {
                let points = PlotPoints::from(run.clone());
                if run.len() == 1 {
                    pui.points(
                        Points::new("Jitter", points)
                            .id(("jitter-dot", i))
                            .radius(1.5)
                            .color(color),
                    );
                } else {
                    pui.line(
                        Line::new("Jitter", points)
                            .id(("jitter", i))
                            .color(color)
                            .width(1.5)
                            .fill(0.0)
                            .fill_alpha(0.12),
                    );
                }
            }
        })
        .response;
    // The scale goes in the name rather than on the right, where it would read as the
    // end of the graph's. A backing keeps the name readable over the line.
    let painter = ui.painter();
    let name = format!("Jitter · 0–{} ms", series::latency_tick(top));
    let galley = painter.layout_no_wrap(name, theme::font(11.5), p.text_muted);
    let pos = rect.left_top() + vec2(4.0, 1.0);
    let backing = Rect::from_min_size(pos, galley.size()).expand2(vec2(3.0, 0.0));
    painter.rect_filled(backing, CornerRadius::same(3), p.surface.gamma_multiply(0.8));
    painter.galley(pos, galley, p.text_muted);
    response
}

#[allow(clippy::too_many_arguments)]
fn hover_text(
    pos: &HoverPosition<'_>,
    history: &History,
    jitter: &[Vec<[f64; 2]>],
    switches: &[Switch],
    route_changes: &[RouteChange],
    clock: &Clock,
    interval: f64,
    secs_per_point: f64,
) -> Option<String> {
    let t = match *pos {
        HoverPosition::NearDataPoint { position, .. } | HoverPosition::Elsewhere { position } => position.x,
    };
    let max_dt = (interval * 0.75).max(secs_per_point * 4.0);
    let text = match series::nearest(history, t, max_dt) {
        Some(sample) => match sample.outcome {
            Outcome::Reply { rtt_ms } => {
                let jitter = series::jitter_near(jitter, sample.t, max_dt)
                    .map(|ms| format!("\nJitter {}", format::ms_unit(ms)))
                    .unwrap_or_default();
                Some(format!("{}{jitter}\n{}", format::ms_unit(rtt_ms), clock.time(sample.t)))
            }
            Outcome::Lost(status) => Some(format!("No reply: {}\n{}", status.label(), clock.time(sample.t))),
            Outcome::Refused => Some(format!("Connection refused\n{}", clock.time(sample.t))),
            Outcome::Pending => None,
        },
        None => Some(clock.time(t)),
    };
    let note = match switches.iter().find(|s| (s.at - t).abs() <= max_dt) {
        Some(switch) => Some(format!("Switched to {} from {}", switch.to, switch.from)),
        None => route_changes
            .iter()
            .find(|change| (change.at - t).abs() <= max_dt)
            .map(route_history::change_note),
    };
    match note {
        Some(note) => Some(text.map_or_else(|| note.clone(), |text| format!("{note}\n{text}"))),
        None => text,
    }
}

fn lane_menu(response: &Response, state: &State, index: usize, out: &mut LanesOutput) {
    let (host, networks) = (&state.hosts[index], &state.networks);
    response.context_menu(|ui| {
        if ui
            .add_enabled(host.addr.is_some(), Button::new("Trace route"))
            .on_hover_text("Find every hop on the way to this host and keep measuring each one")
            .clicked()
        {
            out.actions.push(LaneAction::TraceRoute(host.id));
            ui.close();
        }
        if let Some(exit) = &host.exit
            && ui
                .button(format!("Rename {}…", networks.name(exit.asn)))
                .on_hover_text(
                    "Call the network this host's traffic leaves through something else, everywhere in FerrisPing",
                )
                .clicked()
        {
            out.actions.push(LaneAction::RenameNetwork(exit.asn));
            ui.close();
        }
        if ui
            .button("Alerts…")
            .on_hover_text("Which of this host's events show a notification, and limits of its own")
            .clicked()
        {
            out.actions.push(LaneAction::Alerts(host.id));
            ui.close();
        }
        ui.separator();
        if ui
            .button("Rename…")
            .on_hover_text("Give this host a name of your own. Its address stays beside the name.")
            .clicked()
        {
            out.actions.push(LaneAction::Rename(host.id));
            ui.close();
        }
        let address = host.address();
        if ui.button(format!("Copy {address}")).clicked() {
            out.actions.push(LaneAction::Copy(address));
            ui.close();
        }
        ui.separator();
        if ui.add_enabled(index > 0, Button::new("Move up")).clicked() {
            out.actions.push(LaneAction::Move(host.id, index - 1));
            ui.close();
        }
        if ui
            .add_enabled(index + 1 < state.hosts.len(), Button::new("Move down"))
            .clicked()
        {
            out.actions.push(LaneAction::Move(host.id, index + 1));
            ui.close();
        }
        ui.separator();
        if ui.button("Remove").clicked() {
            out.actions.push(LaneAction::Remove(host.id));
            ui.close();
        }
        if let Some(net @ [a, b, c]) = subnet(host) {
            let together = state.hosts.iter().filter(|h| subnet(h) == Some(net));
            let ids: Vec<HostId> = together.map(|h| h.id).collect();
            if ids.len() > 1
                && ui
                    .button(format!("Remove all {} in {a}.{b}.{c}.0/24", ids.len()))
                    .on_hover_text("Stop watching every host with an address in this subnet, and keep the rest")
                    .clicked()
            {
                out.actions.push(LaneAction::RemoveAll(ids));
                ui.close();
            }
        }
    });
}

/// Column title over the host info, if there's room for it, and time labels over the
/// graphs that line up with the graphs' grid lines.
fn paint_header(ui: &Ui, rect: Rect, title: bool, axis: Option<&PlotTransform>, clock: &Clock, p: &Palette) {
    let painter = ui.painter();
    if title {
        painter.text(
            pos2(rect.left() + 26.0, rect.center().y + 1.0),
            Align2::LEFT_CENTER,
            "HOST",
            theme::font_semibold(11.0),
            p.text_muted,
        );
    }
    painter.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, p.border));
    let Some(transform) = axis else {
        return;
    };
    let frame = *transform.frame();
    let bounds = transform.bounds();
    let (lo, hi) = (bounds.min()[0], bounds.max()[0]);
    let secs_per_point = (hi - lo) / frame.width().max(1.0) as f64;
    let step = series::label_step(secs_per_point);
    for (t, _) in series::aligned(lo, hi, step, |t| clock.utc_offset_secs(t)) {
        let x = transform.position_from_point_x(t);
        let text = if step >= 86_400.0 {
            clock.day(t)
        } else if step >= 60.0 {
            clock.time_short(t)
        } else {
            clock.time(t)
        };
        let galley = painter.layout_no_wrap(text, theme::font(12.0), p.text_muted);
        let half = galley.size().x / 2.0;
        // Only whole labels: one cut off at either edge reads as a different time.
        if x - half < frame.left() || x + half > frame.right() {
            continue;
        }
        let top = rect.center().y - galley.size().y / 2.0;
        painter.galley(pos2(x - half, top), galley, p.text_muted);
        painter.vline(
            x,
            (rect.bottom() - 5.0)..=(rect.bottom() - 1.0),
            Stroke::new(1.0, p.axis),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `count` lanes fit in `room` without scrolling.
    fn fit(room: f32, count: usize) -> bool {
        let (height, _) = lane_size(room, count);
        HEADER_HEIGHT + 2.0 + count as f32 * height <= room
    }

    #[test]
    fn lanes_shrink_then_go_compact_then_scroll() {
        // The usual window, 820 points tall, gives the lanes 697.
        assert_eq!(lane_size(697.0, 2), (170.0, LaneStyle::Full));
        assert_eq!(lane_size(697.0, 7), (95.0, LaneStyle::Full));
        assert_eq!(lane_size(697.0, 8), (83.0, LaneStyle::Compact));
        assert_eq!(lane_size(697.0, 20), (MIN_COMPACT_HEIGHT, LaneStyle::Compact));
        assert!(fit(697.0, 14));
        assert!(!fit(697.0, 20), "the shortest lanes scroll");
    }

    #[test]
    fn a_laptop_screen_fits_six_full_lanes_or_a_dozen_compact_ones() {
        // 1920 × 1200 at 150% is 1280 × 800 points. Less the taskbar, the title bar,
        // and FerrisPing's toolbar and status bar, that leaves the lanes 589.
        assert_eq!(lane_size(589.0, 6).1, LaneStyle::Full);
        assert!(fit(589.0, 6));
        assert!(fit(589.0, 12));
    }
}
