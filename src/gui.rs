//! The plot window: a side panel with settings and the plot itself.

use crate::hist::{self, BinRule, Height, Histogram};
use crate::lod::{decimate_line, decimate_path, decimate_points};
use crate::model::{Geom, Kind, PlotState, Series};
use crate::scale::{log_label, log_ticks, to_log};
use crate::view3d::{Series3d, View3d};
use eframe::egui;
use egui_plot::{
  Bar, BarChart, Corner, GridInput, GridMark, HoverPosition, Legend, Line, Plot, PlotPoint,
  PlotPoints, PlotResponse, PlotUi, Points,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Series with more points than this are decimated to what fits on screen.
const LOD_MIN: usize = 5_000;
/// Screen points between the kept points of a large unsorted line.
const MIN_PATH_GAP: f64 = 0.5;

/// Ids of the x–y and histogram plots. Fixed, so that the tests can read their transforms.
const XY_PLOT_ID: &str = "complot_plot";
const HIST_PLOT_ID: &str = "complot_hist";

/// How long the note after a copy stays on screen, in seconds.
const COPY_NOTE_SECS: f64 = 1.2;

/// Tableau 10, cycled by series index.
const PALETTE: [egui::Color32; 10] = [
  egui::Color32::from_rgb(0x4e, 0x79, 0xa7),
  egui::Color32::from_rgb(0xf2, 0x8e, 0x2b),
  egui::Color32::from_rgb(0xe1, 0x57, 0x59),
  egui::Color32::from_rgb(0x76, 0xb7, 0xb2),
  egui::Color32::from_rgb(0x59, 0xa1, 0x4f),
  egui::Color32::from_rgb(0xed, 0xc9, 0x48),
  egui::Color32::from_rgb(0xb0, 0x7a, 0xa1),
  egui::Color32::from_rgb(0xff, 0x9d, 0xa7),
  egui::Color32::from_rgb(0x9c, 0x75, 0x5f),
  egui::Color32::from_rgb(0xba, 0xb0, 0xac),
];

/// Colours of cursors C1 and C2.
const CURSOR_COLORS: [egui::Color32; 2] = [
  egui::Color32::from_rgb(0xff, 0xb0, 0x00),
  egui::Color32::from_rgb(0x00, 0xb4, 0xd8),
];
/// Screen points from a cursor or level line within which a press grabs it.
const CURSOR_GRAB: f32 = 6.0;
/// Width of the cursor and level lines, in screen points.
const CURSOR_WIDTH: f32 = 2.0;

/// Settings panel width when expanded, the default and the range it can be dragged over.
const SETTINGS_DEFAULT: f32 = 210.0;
const SETTINGS_MIN: f32 = 200.0;
const SETTINGS_MAX: f32 = 400.0;

/// Settings panel width when hidden: just wide enough for its button.
const SETTINGS_HIDDEN: f32 = 32.0;

/// Button glyphs, present in egui's default proportional font.
const HIDE_GLYPH: &str = "⏴";
const SHOW_GLYPH: &str = "⏵";

/// Side of the colour swatch of a series row, and the width of the geometry box beside its name.
const SWATCH: f32 = 10.0;
const GEOM_BOX: f32 = 76.0;

/// The geometries, in the order their choices are listed.
const GEOMS: [Geom; 3] = [Geom::Points, Geom::Lines, Geom::Both];

/// Opens the window for plot `name` and blocks until it is closed.
///
/// `on_start` runs once the egui context exists; the server uses it to
/// start accepting connections with a context it can request repaints from.
pub fn run(
  name: &str,
  state: Arc<Mutex<PlotState>>,
  on_start: Box<dyn FnOnce(egui::Context) + Send>,
) -> Result<(), String> {
  let viewport = egui::ViewportBuilder::default()
    .with_title(format!("complot — {name}"))
    .with_inner_size([900.0, 560.0])
    .with_min_inner_size([480.0, 320.0])
    .with_app_id("complot")
    .with_icon(Arc::new(app_icon()));
  let options = eframe::NativeOptions {
    viewport,
    wgpu_options: wgpu_options(),
    ..Default::default()
  };
  eframe::run_native(
    "complot",
    options,
    Box::new(move |cc| {
      on_start(cc.egui_ctx.clone());
      Ok(Box::new(PlotApp::new(name, state)))
    }),
  )
  .map_err(|e| e.to_string())
}

/// The window icon, compiled in so that complot stays a single file. Made by
/// `assets/make_icon.py`.
fn app_icon() -> egui::IconData {
  eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
    .expect("the icon is a valid PNG")
}

/// The wgpu setup of the window.
///
/// On Windows wgpu prefers Vulkan when a driver is installed, and some
/// Vulkan drivers or layers crash the process at startup (0xc0000005), so Vulkan is left out there unless `WGPU_BACKEND` asks for it.
fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
  let mut config = eframe::egui_wgpu::WgpuConfiguration::default();
  if cfg!(windows)
    && eframe::wgpu::Backends::from_env().is_none()
    && let eframe::egui_wgpu::WgpuSetup::CreateNew(create_new) = &mut config.wgpu_setup
  {
    create_new.instance_descriptor.backends =
      eframe::wgpu::Backends::DX12 | eframe::wgpu::Backends::GL;
  }
  config
}

/// Where the settings panel was drawn in a frame. The tests check these rects.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
struct PanelRects {
  /// Outer rect of the panel, frame included.
  outer: egui::Rect,
  /// Rect of the content, as laid out.
  content: egui::Rect,
  /// Rect of the button that hides or shows the panel.
  button: egui::Rect,
}

/// How the bars of a histogram's series share each bin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistLayout {
  /// Side by side, one bar per series.
  Side,
  /// Stacked, each series on the ones before it.
  Stack,
}

/// A histogram and the key it was computed for: data version, bin rule and series count. The
/// values are binned in log10 if `log_x`.
struct HistCache {
  key: (u64, BinRule, usize),
  log_x: bool,
  /// `None` when there are no values.
  hist: Option<Histogram>,
}

/// The series with their points mapped to log10 on the log axes, and the points left out.
struct LogCache {
  /// Data version, log axes (x, y) and series count the cache was built for.
  key: (u64, [bool; 2], usize),
  series: Vec<Series>,
  /// Per series, where a run of kept points starts after left-out points; see `log_series`.
  starts: Vec<Vec<usize>>,
  /// Points left out because a coordinate has no place on a log axis.
  dropped: usize,
}

/// What the copy menu offers. A right click freezes it, so that the menu shows and copies the
/// values of the click whatever the pointer does while the menu is open. Values are as the axes
/// show them: 10^v on a log axis.
struct CopyMenu {
  /// Where the click was. The menu opens here, and the note appears here.
  at: egui::Pos2,
  /// Series and (x, y) of the data point the hover snapped to, if it did.
  point: Option<(String, [f64; 2])>,
  /// (x, y) of the cursor.
  cursor: [f64; 2],
  /// The click as a cursor is placed: fraction of the view width, y in plot coordinates.
  place: [f64; 2],
  /// The snapped series, if it is sorted, so that it can trigger.
  trigger_series: Option<String>,
}

/// The note after a copy, drawn at the menu until [`COPY_NOTE_SECS`] have passed.
struct CopyNote {
  at: egui::Pos2,
  text: String,
  /// egui time of the copy.
  since: f64,
}

/// Direction in which a series must cross the trigger level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
  Rising,
  Falling,
  Either,
}

/// The trigger: series `series` crossing the level (y) of cursor C1 on `edge`. The crossing is
/// held at the x of C1 on screen.
#[derive(Clone, Debug, PartialEq)]
struct Trigger {
  series: String,
  edge: Edge,
}

/// The cursors of the x–y plot and the trigger. As on an oscilloscope, a cursor stays at its place
/// on screen while the view moves; [`cursors_in_view`] gives its x in the data.
#[derive(Debug, Default)]
struct Cursors {
  /// C1 and C2: (fraction of the view width from its left, y in drawn coordinates). The series
  /// are read at the x; the y is the level when C1 triggers.
  at: [Option<[f64; 2]>; 2],
  /// Set only while C1 is placed.
  trigger: Option<Trigger>,
  /// The line being dragged, while the primary button is held.
  dragging: Option<Grab>,
  /// Whether the trigger found no crossing with a full window after it, as of the last frame.
  waiting: bool,
  /// Whether follow was last turned off (Space, the Follow box): the trigger holds the view too,
  /// as a scope's Stop does. Turning follow on runs it again.
  stopped: bool,
}

/// A line of the cursors that the pointer can drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grab {
  /// The vertical line of cursor C1 (0) or C2 (1): moves its x.
  Cursor(usize),
  /// The horizontal line of the trigger level: moves the y of C1.
  Level,
}

impl Grab {
  /// The pointer shape over the line, which says how it moves.
  fn icon(self) -> egui::CursorIcon {
    match self {
      Grab::Cursor(_) => egui::CursorIcon::ResizeHorizontal,
      Grab::Level => egui::CursorIcon::ResizeVertical,
    }
  }
}

/// One entry of the legend drawn while cursors are placed: a dot and `text` in the body font, then
/// `small` rows in a smaller font. `id` is the plot item a click on the entry hides or shows.
#[derive(Debug, PartialEq)]
struct LegendRow {
  id: Option<egui::Id>,
  color: egui::Color32,
  text: String,
  small: Vec<String>,
}

/// Settings and view state of one window. Settings live in memory only.
struct PlotApp {
  name: String,
  state: Arc<Mutex<PlotState>>,
  point_radius: f32,
  line_width: f32,
  legend: bool,
  /// Corner of the x–y and histogram legend, chosen in the right-click menu.
  legend_corner: Corner,
  grid: bool,
  /// Per-series buffer limit shown in the panel, 0 = unlimited.
  max_points: usize,
  /// Set by the Fit button; the next frame turns follow on.
  fit_request: bool,
  /// Set when the Follow checkbox changes; the next frame applies it.
  follow_request: Option<bool>,
  /// Whether the plot is following the data (auto-bounds), as of the last frame.
  follow: bool,
  /// Title last sent to the window, so that only changes are sent.
  applied_title: Option<String>,
  /// Points drawn and points stored in the last frame, if a series was decimated.
  decimated: Option<(usize, usize)>,
  /// Whether the settings panel is expanded.
  settings_open: bool,
  /// Bin rule of a histogram.
  bin_rule: BinRule,
  hist_layout: HistLayout,
  /// What the bars of a histogram measure.
  hist_height: Height,
  /// The histogram of the data, shared by the status line and the plot.
  hist_cache: Option<HistCache>,
  /// Log scale of the x, y and z axes.
  log: [bool; 3],
  /// The series mapped to log10, shared by the x–y plot and the histogram.
  log_cache: Option<LogCache>,
  /// Points left out for a value ≤ 0 on a log axis, as of the last frame.
  dropped: usize,
  /// Camera and display state of the 3D view.
  view3d: View3d,
  /// The copy menu of the last right click on a plot, whose values it keeps.
  copy_menu: Option<CopyMenu>,
  /// The note of the last copy, while it is shown.
  copy_note: Option<CopyNote>,
  /// Cursors and trigger of the x–y plot.
  cursors: Cursors,
}

/// Locks the plot state. A poisoned lock is still used, since a panic cannot leave the data invalid.
fn lock(state: &Mutex<PlotState>) -> MutexGuard<'_, PlotState> {
  state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Locks the plot state with the points and z values of every series contiguous, so that
/// they can be sliced.
fn lock_contiguous(state: &Mutex<PlotState>) -> MutexGuard<'_, PlotState> {
  let mut st = lock(state);
  for s in st.series.iter_mut() {
    s.points.make_contiguous();
    if let Some(z) = s.z.as_mut() {
      z.make_contiguous();
    }
  }
  st
}

/// Colour of series `i`, cycling through [`PALETTE`].
fn palette(i: usize) -> egui::Color32 {
  PALETTE[i % PALETTE.len()]
}

/// Whether a series drawn with `geom` has markers.
fn has_points(geom: Geom) -> bool {
  geom != Geom::Lines
}

/// Whether a series drawn with `geom` has a line.
fn has_lines(geom: Geom) -> bool {
  geom != Geom::Points
}

/// Name of a geometry, as the choices show it.
fn geom_name(geom: Geom) -> &'static str {
  match geom {
    Geom::Points => "Points",
    Geom::Lines => "Lines",
    Geom::Both => "Both",
  }
}

/// Whether some series of `st` is drawn with a geometry that `pred` accepts. With no series,
/// the default geometry stands in.
fn any_drawn(st: &PlotState, pred: fn(Geom) -> bool) -> bool {
  if st.series.is_empty() {
    pred(st.default_geom)
  } else {
    st.series.iter().any(|s| pred(st.geom_of(&s.name)))
  }
}

/// Range to decimate a series over, as `[x0, x1, y0, y1]`.
///
/// An axis that follows the data (`auto`) uses the data's extent, so that
/// points arriving outside the view are kept and the view can grow. The other
/// axes use the visible bounds `min` and `max`.
fn decimation_range(
  points: &[PlotPoint],
  sorted: bool,
  auto: egui::Vec2b,
  min: [f64; 2],
  max: [f64; 2],
) -> [f64; 4] {
  let mut range = [min[0], max[0], min[1], max[1]];
  if auto.any()
    && let Some(data) = data_extent(points, sorted)
  {
    if auto.x {
      range[0..2].copy_from_slice(&data[0..2]);
    }
    if auto.y {
      range[2..4].copy_from_slice(&data[2..4]);
    }
  }
  range
}

/// Extent of `points` as `[x0, x1, y0, y1]`, or `None` if there are none.
/// For sorted points the x range is read from the first and last point.
fn data_extent(points: &[PlotPoint], sorted: bool) -> Option<[f64; 4]> {
  let (first, last) = (points.first()?, points.last()?);
  let (mut x0, mut x1) = (f64::INFINITY, f64::NEG_INFINITY);
  let (mut y0, mut y1) = (f64::INFINITY, f64::NEG_INFINITY);
  for p in points {
    y0 = y0.min(p.y);
    y1 = y1.max(p.y);
    if !sorted {
      x0 = x0.min(p.x);
      x1 = x1.max(p.x);
    }
  }
  if sorted {
    x0 = first.x;
    x1 = last.x;
  }
  Some([x0, x1, y0, y1])
}

/// A slider with its label on the line above, the slider filling the rest of the row.
fn slider(ui: &mut egui::Ui, label: &str, value: &mut f32, range: RangeInclusive<f32>) {
  ui.label(label);
  ui.scope(|ui| {
    // The value box after the slider is a DragValue, at least `interact_size.x` wide. One
    // decimal keeps its text ("10.0" at most) within that minimum, so the room left is exact.
    let value_box = ui.spacing().interact_size.x + ui.spacing().item_spacing.x;
    let rail = (ui.available_width() - value_box).max(20.0);
    ui.spacing_mut().slider_width = rail;
    ui.add(egui::Slider::new(value, range).fixed_decimals(1));
  });
}

/// A small button that sets `request` to `open` when clicked. Returns its rect.
fn toggle_button(
  ui: &mut egui::Ui,
  glyph: &str,
  tip: &str,
  request: &mut Option<bool>,
  open: bool,
) -> egui::Rect {
  let response = ui.small_button(glyph).on_hover_text(tip);
  if response.clicked() {
    *request = Some(open);
  }
  response.rect
}

/// Histogram of `series`, the series of `st` mapped to log10 if `log_x`, from `cache` if its key
/// still matches. The points must be contiguous, as [`lock_contiguous`] and [`log_series`] make them.
fn cached_histogram<'a>(
  cache: &'a mut Option<HistCache>,
  rule: BinRule,
  log_x: bool,
  st: &PlotState,
  series: &[Series],
) -> Option<&'a Histogram> {
  let key = (st.version, rule, st.series.len());
  if cache
    .as_ref()
    .is_none_or(|c| c.key != key || c.log_x != log_x)
  {
    let slices: Vec<&[PlotPoint]> = series.iter().map(|s| s.points.as_slices().0).collect();
    *cache = Some(HistCache {
      key,
      log_x,
      hist: hist::histogram(&slices, rule),
    });
  }
  cache.as_ref()?.hist.as_ref()
}

/// The series to draw or bin, with their points mapped to log10 on the axes `logs` (x, y). With
/// no log axis these are the series of `st` themselves. Otherwise they come from `cache`, rebuilt
/// when the data, the axes or the series count change. Also returns where runs of kept points
/// start (empty with no log axis) and the number of points left out.
fn mapped_series<'a>(
  cache: &'a mut Option<LogCache>,
  st: &'a PlotState,
  logs: [bool; 2],
) -> (&'a [Series], &'a [Vec<usize>], usize) {
  if logs == [false; 2] {
    *cache = None;
    return (&st.series, &[], 0);
  }
  let key = (st.version, logs, st.series.len());
  if cache.as_ref().is_none_or(|c| c.key != key) {
    let (series, starts, dropped) = log_series(&st.series, logs);
    *cache = Some(LogCache {
      key,
      series,
      starts,
      dropped,
    });
  }
  // The cache was filled above when it did not match.
  let c = cache.as_ref().expect("the cache was filled above");
  (&c.series, &c.starts, c.dropped)
}

/// Copies of `series` with their points mapped to log10 on the axes `logs` (x, y). A point with
/// a coordinate that has no place on a log axis is left out. Also returns, per series, the
/// indices of the mapped points that start a new run because points were left out just before
/// them (a line must not bridge that gap), and how many points were left out in all.
/// Log is monotonic, so the mapped series keep their order and their `sorted` flag.
fn log_series(series: &[Series], logs: [bool; 2]) -> (Vec<Series>, Vec<Vec<usize>>, usize) {
  let mut dropped = 0;
  let (mapped, starts) = series
    .iter()
    .map(|s| {
      let mut points = VecDeque::with_capacity(s.points.len());
      let mut starts = Vec::new();
      let mut gap = false;
      for p in &s.points {
        let x = if logs[0] { to_log(p.x) } else { Some(p.x) };
        let y = if logs[1] { to_log(p.y) } else { Some(p.y) };
        match x.zip(y) {
          Some((x, y)) => {
            if gap && !points.is_empty() {
              starts.push(points.len());
            }
            gap = false;
            points.push_back(PlotPoint::new(x, y));
          }
          None => {
            dropped += 1;
            gap = true;
          }
        }
      }
      points.make_contiguous();
      let series = Series {
        name: s.name.clone(),
        points,
        sorted: s.sorted,
        ..Default::default()
      };
      (series, starts)
    })
    .unzip();
  (mapped, starts, dropped)
}

/// `points` split at `starts` (ascending indices where a run begins) into runs.
fn runs<'a>(points: &'a [PlotPoint], starts: &[usize]) -> impl Iterator<Item = &'a [PlotPoint]> {
  let bounds: Vec<usize> = std::iter::once(0)
    .chain(
      starts
        .iter()
        .copied()
        .filter(|&i| i > 0 && i < points.len()),
    )
    .chain(std::iter::once(points.len()))
    .collect();
  (0..bounds.len() - 1).map(move |k| &points[bounds[k]..bounds[k + 1]])
}

/// Bars of group `group` of `groups` in each bin of `h`, as (argument, width, height). The
/// heights are `heights[group]`, from [`Histogram::heights`].
///
/// Side by side, the bars of a bin share 90% of its width, one slot per group. Stacked, each
/// bar is centred on its bin, 90% wide. Zero-height bars are kept, so that bars pair by index.
fn bar_layout(
  h: &Histogram,
  heights: &[Vec<f64>],
  layout: HistLayout,
  group: usize,
  groups: usize,
) -> Vec<(f64, f64, f64)> {
  (0..h.bins())
    .map(|b| {
      let height = heights[group][b];
      match layout {
        HistLayout::Side => {
          let bar_w = 0.9 * h.width / groups.max(1) as f64;
          let arg = h.start + b as f64 * h.width + 0.05 * h.width + (group as f64 + 0.5) * bar_w;
          (arg, bar_w, height)
        }
        HistLayout::Stack => (h.center(b), 0.9 * h.width, height),
      }
    })
    .collect()
}

/// Bars of group `group` of `groups` when the heights are on a log axis, as (argument, width,
/// base, height). A log axis has no zero, so the bars rise from the floor: the decade at or below
/// the smallest positive height, and no higher than 1 (so that counts rise from log 1 = 0). A
/// height v > 0 rises from the floor to log10(v), and a height of 0 draws no bar, so it is left
/// out. Stacked, log heights do not add up: the bar of group g spans log10 of the cumulative
/// heights of the groups before it (the floor below the first) up to log10 of those with g.
/// Arguments and widths are those of [`bar_layout`].
fn log_bars(
  h: &Histogram,
  heights: &[Vec<f64>],
  layout: HistLayout,
  group: usize,
  groups: usize,
) -> Vec<(f64, f64, f64, f64)> {
  let floor = heights
    .iter()
    .flatten()
    .copied()
    .filter(|&v| v > 0.0)
    .fold(1.0_f64, f64::min)
    .log10()
    .floor();
  bar_layout(h, heights, layout, group, groups)
    .into_iter()
    .enumerate()
    .filter_map(|(b, (arg, width, value))| {
      if value <= 0.0 {
        return None;
      }
      let (base, top) = match layout {
        HistLayout::Side => (floor, value.log10()),
        HistLayout::Stack => {
          let below: f64 = heights[..group].iter().map(|c| c[b]).sum();
          let base = if below > 0.0 { below.log10() } else { floor };
          (base, (below + value).log10())
        }
      };
      Some((arg, width, base, top - base))
    })
    .collect()
}

/// One bar chart per series, in series order, with bars measured as `height`. Densities and
/// probabilities are per series side by side, and pooled when stacked, so that the whole stack has
/// unit area or sum. In a stack, each
/// chart sits on the ones before it, unless the heights are on a log axis: then each bar is placed
/// by [`log_bars`].
fn bar_charts(
  h: &Histogram,
  layout: HistLayout,
  height: Height,
  series: &[Series],
  log_y: bool,
) -> Vec<BarChart> {
  let heights = h.heights(height, layout == HistLayout::Stack);
  let mut charts: Vec<BarChart> = Vec::with_capacity(series.len());
  for (g, s) in series.iter().enumerate() {
    let color = palette(g);
    // egui_plot's default fill is 20% opaque, too faint to tell stacked bars apart.
    let (fill, stroke) = (color.gamma_multiply(0.6), egui::Stroke::new(1.0, color));
    let bars: Vec<Bar> = if log_y {
      log_bars(h, &heights, layout, g, series.len())
        .into_iter()
        .map(|(arg, width, base, height)| {
          Bar::new(arg, height)
            .base_offset(base)
            .width(width)
            .fill(fill)
            .stroke(stroke)
        })
        .collect()
    } else {
      bar_layout(h, &heights, layout, g, series.len())
        .into_iter()
        .map(|(arg, width, height)| Bar::new(arg, height).width(width).fill(fill).stroke(stroke))
        .collect()
    };
    let chart = BarChart::new(s.name.as_str(), bars).color(color);
    let chart = match layout {
      HistLayout::Stack if !log_y => {
        let below: Vec<&BarChart> = charts.iter().collect();
        chart.stack_on(&below)
      }
      _ => chart,
    };
    charts.push(chart);
  }
  charts
}

/// Applies a Follow or Fit request to `plot_ui`. Returns the auto-bounds in effect.
fn apply_follow(plot_ui: &mut PlotUi<'_>, request: Option<bool>) -> egui::Vec2b {
  match request {
    Some(on) => {
      plot_ui.set_auto_bounds(on);
      on.into()
    }
    None => plot_ui.auto_bounds(),
  }
}

/// The hint shown in place of the plot while there is no data, centred in `rect`. When rows came
/// in but none fits the mapping of the window, it asks for other columns instead.
fn paint_waiting(ui: &egui::Ui, rect: egui::Rect, st: &PlotState, name: &str) {
  let text = if st.mapping().is_some() && st.skipped > 0 {
    "no row fits this mapping: choose the columns above".to_string()
  } else {
    format!("waiting for data…  complot {name} -y 1")
  };
  ui.painter().text(
    rect.center(),
    egui::Align2::CENTER_CENTER,
    text,
    egui::FontId::proportional(16.0),
    ui.visuals().weak_text_color(),
  );
}

/// Width of the column drop-downs of the mapping strip, and the characters their text may show.
/// The text is cut to fit, since a longer one would stretch its drop-down over the strip.
const STRIP_COMBO_WIDTH: f32 = 120.0;
const STRIP_TEXT_CHARS: usize = 14;

/// `text` cut to `STRIP_TEXT_CHARS` characters, the last one an ellipsis if it is cut.
fn strip_text(text: &str) -> String {
  if text.chars().count() <= STRIP_TEXT_CHARS {
    text.to_string()
  } else {
    text
      .chars()
      .take(STRIP_TEXT_CHARS - 1)
      .chain(['…'])
      .collect()
  }
}

/// A drop-down titled `label` that maps an aesthetic to one of `columns`, or to none of them, shown
/// as `none`. Returns the choice picked now, if it differs from `current`. A `current` that is not
/// in `columns` (it came from an earlier file) still shows, so that it can be seen and changed.
fn column_combo(
  ui: &mut egui::Ui,
  label: &str,
  none: &str,
  columns: &[String],
  current: Option<&str>,
) -> Option<Option<String>> {
  let mut picked = None;
  ui.label(label);
  egui::ComboBox::from_id_salt(label)
    .width(STRIP_COMBO_WIDTH)
    .truncate()
    .selected_text(strip_text(current.unwrap_or(none)))
    .show_ui(ui, |ui| {
      for choice in std::iter::once(None).chain(columns.iter().map(|c| Some(c.as_str()))) {
        let on = choice == current;
        if ui.selectable_label(on, choice.unwrap_or(none)).clicked() && !on {
          picked = Some(choice.map(String::from));
        }
      }
    });
  picked
}

/// Grid marks of a log axis over `bounds`, which are exponents. Whole decades get step 1 and the
/// subdivisions 0.1, so that egui_plot draws the decades stronger.
fn log_grid(input: GridInput) -> Vec<GridMark> {
  log_ticks(input.bounds.0, input.bounds.1, 10)
    .into_iter()
    .map(|value| {
      let decade = (value - value.round()).abs() < 1e-9;
      GridMark {
        value,
        step_size: if decade { 1.0 } else { 0.1 },
      }
    })
    .collect()
}

/// Label of a log axis at `mark`: the value 10^`mark.value`.
fn log_axis_label(mark: GridMark, _range: &RangeInclusive<f64>) -> String {
  log_label(mark.value)
}

/// Axis title, with " (log)" after the label on a log axis. A linear axis without a label stays
/// without one.
fn axis_title(label: &str, log: bool) -> String {
  match (label.is_empty(), log) {
    (_, false) => label.to_string(),
    (true, true) => "(log)".to_string(),
    (false, true) => format!("{label} (log)"),
  }
}

/// `v` as the axis shows it: 10^v on a log axis, else `v`.
fn unlog(v: f64, log: bool) -> f64 {
  if log { 10f64.powf(v) } else { v }
}

/// Id of the copy menu. Both plots use it, so that a click that changes the kind closes the menu.
fn copy_menu_id() -> egui::Id {
  egui::Id::new("complot_copy_menu")
}

/// Where a right click inside the plot `response` landed, this frame. The legend rows sense
/// clicks, so a right click on the legend reaches the plot only through here.
fn right_click_at(ui: &egui::Ui, response: &egui::Response) -> Option<egui::Pos2> {
  let at = ui.input(|i| {
    i.pointer
      .secondary_clicked()
      .then(|| i.pointer.interact_pos())
      .flatten()
  })?;
  response.rect.contains(at).then_some(at)
}

/// `v` as the plot draws it: log10 on a log axis, else `v`. `None` where a log axis has no place
/// for `v`.
fn drawn_value(v: f64, log: bool) -> Option<f64> {
  if log { to_log(v) } else { Some(v) }
}

/// The sample of series `name` that the plot draws at `at`, as it was pushed. Both sides use
/// [`drawn_value`], so a drawn point equals its sample's drawn value exactly.
fn sample_at(st: &PlotState, name: &str, at: [f64; 2], logs: [bool; 2]) -> Option<[f64; 2]> {
  let series = st.series.iter().find(|s| s.name == name)?;
  series.points.iter().find_map(|p| {
    let x = drawn_value(p.x, logs[0])?;
    let y = drawn_value(p.y, logs[1])?;
    (x == at[0] && y == at[1]).then_some([p.x, p.y])
  })
}

/// y of the points `pts`, sorted by x, at `x`: linear between the two points around `x`, exact at
/// a point. `None` for no points or `x` outside the first..=last x.
fn value_at(pts: &[PlotPoint], x: f64) -> Option<f64> {
  let (first, last) = (pts.first()?, pts.last()?);
  if x < first.x || x > last.x {
    return None;
  }
  let i = pts.partition_point(|p| p.x < x);
  let p1 = pts[i];
  if p1.x == x {
    return Some(p1.y);
  }
  // i > 0 here: x >= first.x and p1.x > x, so the first point is not past x.
  let p0 = pts[i - 1];
  Some(p0.y + (x - p0.x) / (p1.x - p0.x) * (p1.y - p0.y))
}

/// x of the latest crossing of `level` on `edge` by the points `pts`, sorted by x, among the
/// pairs of neighbours whose second point has x ≤ `until`. Between p0 and p1, Rising is
/// p0.y < level ≤ p1.y, Falling is p0.y > level ≥ p1.y, Either is one of the two; the x is
/// interpolated linearly (p1.x when p0.x == p1.x).
fn crossing(pts: &[PlotPoint], level: f64, edge: Edge, until: f64) -> Option<f64> {
  let end = pts.partition_point(|p| p.x <= until);
  // shortcut: scans back to the start when nothing crosses, O(n) per frame; bound the scan if huge series stall.
  for i in (1..end).rev() {
    let (p0, p1) = (pts[i - 1], pts[i]);
    let rising = p0.y < level && level <= p1.y;
    let falling = p0.y > level && level >= p1.y;
    let hit = match edge {
      Edge::Rising => rising,
      Edge::Falling => falling,
      Edge::Either => rising || falling,
    };
    if hit {
      if p0.x == p1.x {
        return Some(p1.x);
      }
      return Some(p0.x + (level - p0.y) / (p1.y - p0.y) * (p1.x - p0.x));
    }
  }
  None
}

/// The entries of the legend while cursors are placed. `series` are as drawn (log10 on a log
/// axis, see [`log_series`]); shown values are unlogged with [`unlog`] and written with [`sig4`].
fn legend_rows(cursors: &Cursors, series: &[Series], logs: [bool; 2]) -> Vec<LegendRow> {
  let [c1, c2] = cursors.at;
  if c1.is_none() && c2.is_none() {
    return Vec::new();
  }
  let ux = |v: f64| unlog(v, logs[0]);
  let uy = |v: f64| unlog(v, logs[1]);
  let dx = match (c1, c2) {
    (Some([x1, _]), Some([x2, _])) => Some(ux(x2) - ux(x1)),
    _ => None,
  };
  let mut rows = Vec::new();
  if let Some([x1, y1]) = c1 {
    let small = cursors
      .trigger
      .iter()
      .map(|t| {
        let glyph = match t.edge {
          Edge::Rising => "⏶",
          Edge::Falling => "⏷",
          Edge::Either => "⏶⏷",
        };
        let wait = if cursors.stopped {
          " · stopped"
        } else if cursors.waiting {
          " · waiting"
        } else {
          ""
        };
        format!("trigger {} {} {}{wait}", t.series, glyph, sig4(uy(y1)))
      })
      .collect();
    rows.push(LegendRow {
      id: None,
      color: CURSOR_COLORS[0],
      text: format!("C1  x = {}", sig4(ux(x1))),
      small,
    });
  }
  if let Some([x2, _]) = c2 {
    let small = dx
      .map(|dx| vec![format!("Δx {}  1/Δx {}", sig4(dx), sig4(1.0 / dx))])
      .unwrap_or_default();
    rows.push(LegendRow {
      id: None,
      color: CURSOR_COLORS[1],
      text: format!("C2  x = {}", sig4(ux(x2))),
      small,
    });
  }
  for (j, s) in series.iter().enumerate() {
    let pts = s.points.as_slices().0;
    let mut parts = Vec::new();
    let mut ys = [None; 2];
    for (i, c) in [c1, c2].into_iter().enumerate() {
      let Some([x, _]) = c else { continue };
      ys[i] = if s.sorted { value_at(pts, x) } else { None };
      let v = ys[i].map_or("–".to_string(), |y| sig4(uy(y)));
      parts.push(format!("C{} {}", i + 1, v));
    }
    let mut small = Vec::new();
    if !parts.is_empty() {
      small.push(parts.join("  "));
    }
    if let (Some(dx), Some(y1), Some(y2)) = (dx, ys[0], ys[1]) {
      let dy = uy(y2) - uy(y1);
      small.push(format!("Δy {}  m {}", sig4(dy), sig4(dy / dx)));
    }
    rows.push(LegendRow {
      // The id egui_plot gives an item named `s.name`: `Id::new(&name)` hashes as the str does.
      id: Some(egui::Id::new(s.name.as_str())),
      color: palette(j),
      text: s.name.clone(),
      small,
    });
  }
  rows
}

/// Where the screen x `x` lies across the plot `frame`, as a fraction of its width from the left.
fn view_fraction(frame: &egui::Rect, x: f32) -> f64 {
  f64::from((x - frame.left()) / frame.width().max(1.0))
}

/// The cursors `at` with their x in drawn coordinates, in the view of `transform`.
fn cursors_in_view(
  at: [Option<[f64; 2]>; 2],
  transform: &egui_plot::PlotTransform,
) -> [Option<[f64; 2]>; 2] {
  let (min, max) = (transform.bounds().min()[0], transform.bounds().max()[0]);
  at.map(|c| c.map(|[f, y]| [min + f * (max - min), y]))
}

/// The line of `cursors` nearest to the screen point `pointer`, if within [`CURSOR_GRAB`] points
/// of it: a cursor line, or the level line while a trigger is set. `transform` is the plot's, as
/// it was drawn.
fn grab_line(
  cursors: &Cursors,
  transform: &egui_plot::PlotTransform,
  pointer: egui::Pos2,
) -> Option<Grab> {
  let frame = transform.frame();
  let lines = cursors.at.iter().enumerate().filter_map(|(i, c)| {
    let [f, _] = (*c)?;
    let d = (frame.left() + f as f32 * frame.width() - pointer.x).abs();
    Some((Grab::Cursor(i), d))
  });
  let level = cursors.trigger.as_ref().and(cursors.at[0]).map(|[_, y]| {
    (
      Grab::Level,
      (transform.position_from_point_y(y) - pointer.y).abs(),
    )
  });
  lines
    .chain(level)
    .filter(|(_, d)| *d <= CURSOR_GRAB)
    .min_by(|a, b| a.1.total_cmp(&b.1))
    .map(|(grab, _)| grab)
}

/// Draws the legend `rows` of the cursors in `corner` of the plot `frame`, as egui_plot draws its
/// own: a click on a series row shows or hides the series in the plot `plot_id`.
fn cursor_legend(
  ui: &mut egui::Ui,
  frame: egui::Rect,
  corner: Corner,
  rows: &[LegendRow],
  plot_id: egui::Id,
) {
  let ctx = ui.ctx().clone();
  let memory = egui_plot::PlotMemory::load(&ctx, plot_id);
  let (main_dir, align) = match corner {
    Corner::RightTop => (egui::Direction::TopDown, egui::Align::RIGHT),
    Corner::RightBottom => (egui::Direction::BottomUp, egui::Align::RIGHT),
    Corner::LeftTop => (egui::Direction::TopDown, egui::Align::LEFT),
    Corner::LeftBottom => (egui::Direction::BottomUp, egui::Align::LEFT),
  };
  let layout = egui::Layout::from_main_dir_and_cross_align(main_dir, align);
  let mut legend_ui = ui.new_child(
    egui::UiBuilder::new()
      .max_rect(frame.shrink(4.0))
      .layout(layout),
  );
  let visuals = legend_ui.visuals().clone();
  let background = egui::Frame {
    inner_margin: egui::vec2(8.0, 4.0).into(),
    corner_radius: visuals.window_corner_radius,
    shadow: egui::Shadow::NONE,
    fill: visuals.extreme_bg_color,
    stroke: visuals.window_stroke(),
    ..Default::default()
  }
  .multiply_with_opacity(0.75);
  let mut clicked = None;
  background.show(&mut legend_ui, |ui| {
    // Rows run top to bottom in both halves of the plot.
    ui.with_layout(egui::Layout::top_down(align), |ui| {
      // The small rows belong to the row above them, so they sit close.
      ui.spacing_mut().item_spacing.y = 1.0;
      for row in rows {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let galley = ui
          .painter()
          .layout_no_wrap(row.text.clone(), font, ui.visuals().text_color());
        let size = galley.size().y;
        let spacing = size / 5.0;
        let sense = if row.id.is_some() {
          egui::Sense::click()
        } else {
          egui::Sense::hover()
        };
        let (rect, response) =
          ui.allocate_exact_size(egui::vec2(size + spacing + galley.size().x, size), sense);
        let style = *ui.style().interact(&response);
        let painter = ui.painter();
        let centre = egui::pos2(rect.left() + size / 2.0, rect.center().y);
        painter.circle(centre, size * 0.35, style.bg_fill, style.bg_stroke);
        let shown = row.id.is_none_or(|id| {
          !memory
            .as_ref()
            .is_some_and(|m| m.hidden_items.contains(&id))
        });
        if shown {
          painter.circle_filled(centre, size * 0.25, row.color);
        }
        let text_at = egui::pos2(rect.left() + size + spacing, rect.center().y - size / 2.0);
        painter.galley(text_at, galley, style.text_color());
        if response.clicked_by(egui::PointerButton::Primary) {
          clicked = row.id;
        }
        for line in &row.small {
          ui.horizontal(|ui| {
            ui.add_space(size + spacing);
            ui.label(egui::RichText::new(line).small());
          });
        }
      }
    });
  });
  if let (Some(id), Some(mut mem)) = (clicked, memory) {
    if !mem.hidden_items.remove(&id) {
      mem.hidden_items.insert(id);
    }
    mem.store(&ctx, plot_id);
  }
}

/// What a right click on a plot freezes for the copy menu: the cursor, and the data point the
/// hover snapped to, if any. A snapped point copies its sample as pushed, found in `st`; the
/// cursor has none, so it is `10^v` on a log axis. `logs` says which axes are logarithmic.
fn copy_snapshot<R>(
  response: &PlotResponse<R>,
  at: egui::Pos2,
  st: &PlotState,
  snapped: Option<(String, [f64; 2])>,
  logs: [bool; 2],
) -> CopyMenu {
  let cursor = response.transform.value_from_position(at);
  let trigger_series = snapped
    .as_ref()
    .filter(|(name, _)| st.series.iter().any(|s| s.name == *name && s.sorted))
    .map(|(name, _)| name.clone());
  let point = snapped.map(|(series, drawn)| {
    let [x, y] = sample_at(st, &series, drawn, logs)
      .unwrap_or([unlog(drawn[0], logs[0]), unlog(drawn[1], logs[1])]);
    (series, [x, y])
  });
  CopyMenu {
    at,
    point,
    cursor: [unlog(cursor.x, logs[0]), unlog(cursor.y, logs[1])],
    place: [view_fraction(response.transform.frame(), at.x), cursor.y],
    trigger_series,
  }
}

/// Shows the copy menu `menu` over the plot `response`, while it is open. Returns the text of the
/// button clicked, if one was: "x,y" at full precision. `cursors` is given by the x–y plot only,
/// where the menu also places and removes the cursors and sets the trigger.
fn copy_menu_items(
  response: &egui::Response,
  menu: &CopyMenu,
  open: bool,
  legend: &mut bool,
  corner: &mut Corner,
  cursors: Option<&mut Cursors>,
) -> Option<String> {
  let mut copied = None;
  let mut popup = egui::Popup::context_menu(response).id(copy_menu_id());
  if open {
    // A right click on the legend, which the plot response misses.
    popup = popup.open_memory(egui::SetOpenCommand::Bool(true));
  }
  popup.show(|ui| {
    if let Some((series, [x, y])) = &menu.point
      && ui
        .button(format!("Copy point  {series}: {}, {}", sig4(*x), sig4(*y)))
        .clicked()
    {
      copied = Some(format!("{x},{y}"));
      ui.close();
    }
    let [x, y] = menu.cursor;
    if ui
      .button(format!("Copy cursor  {}, {}", sig4(x), sig4(y)))
      .clicked()
    {
      copied = Some(format!("{x},{y}"));
      ui.close();
    }
    if let Some(cursors) = cursors {
      let Cursors {
        at,
        trigger,
        dragging,
        ..
      } = cursors;
      ui.separator();
      if ui.button("Cursor C1 here").clicked() {
        at[0] = Some(menu.place);
        ui.close();
      }
      if ui.button("Cursor C2 here").clicked() {
        at[1] = Some(menu.place);
        ui.close();
      }
      if at.iter().any(Option::is_some) && ui.button("Remove cursors").clicked() {
        *at = [None; 2];
        *trigger = None;
        *dragging = None;
        ui.close();
      }
      if let Some(series) = &menu.trigger_series {
        ui.menu_button(format!("Trigger on {series}"), |ui| {
          for (edge, label) in [
            (Edge::Rising, "⏶ Rising"),
            (Edge::Falling, "⏷ Falling"),
            (Edge::Either, "⏶⏷ Either"),
          ] {
            if ui.button(label).clicked() {
              at[0] = Some(menu.place);
              *trigger = Some(Trigger {
                series: series.clone(),
                edge,
              });
              ui.close();
            }
          }
        });
      }
      if trigger.is_some() && ui.button("Trigger off").clicked() {
        *trigger = None;
        ui.close();
      }
    }
    ui.separator();
    ui.checkbox(legend, "Legend");
    ui.add_enabled_ui(*legend, |ui| {
      for (c, label) in [
        (Corner::RightTop, "↗ Top right"),
        (Corner::RightBottom, "↘ Bottom right"),
        (Corner::LeftTop, "↖ Top left"),
        (Corner::LeftBottom, "↙ Bottom left"),
      ] {
        ui.radio_value(corner, c, label);
      }
    });
  });
  copied
}

/// Hover text of a point: its series, then its values before the log axes, 10^v on a log axis.
fn hover_text(pos: &HoverPosition<'_>, logs: [bool; 2]) -> String {
  let value = |v: f64, log: bool| sig4(unlog(v, log));
  match pos {
    HoverPosition::NearDataPoint {
      plot_name,
      position,
      ..
    } => format!(
      "{plot_name}\nx = {}\ny = {}",
      value(position.x, logs[0]),
      value(position.y, logs[1])
    ),
    HoverPosition::Elsewhere { position } => format!(
      "x = {}\ny = {}",
      value(position.x, logs[0]),
      value(position.y, logs[1])
    ),
  }
}

/// `v` with at most four significant digits: plain from 1e-4 to below 1e4, else scientific.
fn sig4(v: f64) -> String {
  if !v.is_finite() || v == 0.0 {
    return v.to_string();
  }
  let magnitude = v.abs().log10().floor() as i32;
  if (-4..4).contains(&magnitude) {
    let decimals = (3 - magnitude) as usize;
    trim_fraction(&format!("{v:.decimals$}")).to_string()
  } else {
    let scientific = format!("{v:.3e}");
    match scientific.split_once('e') {
      Some((mantissa, exponent)) => format!("{}e{exponent}", trim_fraction(mantissa)),
      None => scientific,
    }
  }
}

/// Drops the trailing zeros of a decimal fraction, and the point too if nothing follows it.
fn trim_fraction(s: &str) -> &str {
  if s.contains('.') {
    s.trim_end_matches('0').trim_end_matches('.')
  } else {
    s
  }
}

impl PlotApp {
  fn new(name: &str, state: Arc<Mutex<PlotState>>) -> Self {
    let max_points = lock(&state).max_points;
    PlotApp {
      name: name.to_string(),
      state,
      point_radius: 2.0,
      line_width: 1.5,
      legend: true,
      legend_corner: Corner::RightTop,
      grid: true,
      max_points,
      fit_request: false,
      follow_request: None,
      // egui_plot starts with auto-bounds on.
      follow: true,
      applied_title: None,
      decimated: None,
      settings_open: true,
      bin_rule: BinRule::default(),
      hist_layout: HistLayout::Side,
      hist_height: Height::Count,
      hist_cache: None,
      log: [false; 3],
      log_cache: None,
      dropped: 0,
      view3d: View3d::default(),
      copy_menu: None,
      cursors: Cursors::default(),
      copy_note: None,
    }
  }

  /// Draws the window: the settings panel, then the plot and the note of a copy.
  fn draw(&mut self, ui: &mut egui::Ui) {
    // Space toggles follow, so that it stops and runs the view. Consumed first, so that it does not
    // also press a focused button; a text field keeps it.
    if !ui.ctx().text_edit_focused()
      && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
    {
      self.follow_request = Some(!self.follow);
    }
    self.side_panel(ui);
    self.mapping_strip(ui);
    self.plot(ui);
    self.show_copy_note(ui.ctx());
  }

  /// The strip above the plot that maps CSV columns to aesthetics. It shows once rows have arrived
  /// and no client set `--aes`. A change redraws the kept rows under the new mapping.
  fn mapping_strip(&mut self, ui: &mut egui::Ui) {
    let (mapping, columns) = {
      let st = lock(&self.state);
      match st.mapping() {
        Some(mapping) => (mapping, st.columns()),
        None => return,
      }
    };
    let mut aes = mapping.clone();
    let mut to_copy: Option<(String, egui::Pos2)> = None;
    egui::Panel::top("mapping").show(ui, |ui| {
      // One row that scrolls when narrow: a drop-down does not wrap inside a wrapped row.
      egui::ScrollArea::horizontal().show(ui, |ui| {
        ui.horizontal(|ui| {
          if let Some(new) = column_combo(ui, "x", "index", &columns, aes.x.as_deref()) {
            let old = std::mem::replace(&mut aes.x, new.clone());
            if let Some(col) = new {
              aes.release_y(&col, old);
            }
          }
          // The popup stays open while several columns are checked, so it closes on outside clicks.
          let mut toggled = None;
          ui.label("y");
          egui::ComboBox::from_id_salt("mapping_y")
            .width(STRIP_COMBO_WIDTH)
            .truncate()
            .selected_text(strip_text(&aes.y.join(", ")))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
              // Columns of an earlier file may still be in y; only those on show count here.
              let shown = columns.iter().filter(|c| aes.y.contains(c)).count();
              for col in &columns {
                let on = aes.y.contains(col);
                let mut checked = on;
                // The last checked column stays checked, so y is never empty.
                let enabled = !(on && shown == 1);
                let check = egui::Checkbox::new(&mut checked, col.as_str());
                if ui.add_enabled(enabled, check).changed() {
                  toggled = Some(col.clone());
                }
              }
            });
          if let Some(col) = toggled {
            // Columns keep their order: a column is in y if it was, or if it is the one toggled.
            aes.y = columns
              .iter()
              .filter(|c| aes.y.contains(c) != (**c == col))
              .cloned()
              .collect();
          }
          if let Some(new) = column_combo(ui, "colour", "none", &columns, aes.g.as_deref()) {
            let old = std::mem::replace(&mut aes.g, new.clone());
            if let Some(col) = new {
              aes.release_y(&col, old);
            }
          }
          if let Some(new) = column_combo(ui, "z", "none", &columns, aes.z.as_deref()) {
            let old = std::mem::replace(&mut aes.z, new.clone());
            if let Some(col) = new {
              aes.release_y(&col, old);
            }
          }
          let spec = aes.to_spec(&columns);
          let button = ui
            .add_enabled(spec.is_some(), egui::Button::new("Copy --aes"))
            .on_hover_text("copy this mapping as a command-line option");
          if button.clicked() {
            to_copy = spec.map(|spec| (format!("--aes \"{spec}\""), button.rect.left_bottom()));
          }
        });
      });
    });
    if let Some((text, at)) = to_copy {
      ui.ctx().copy_text(text.clone());
      self.copy_note = Some(CopyNote {
        at,
        text: format!("Copied {text}"),
        since: ui.ctx().input(|i| i.time),
      });
    }
    if aes != mapping {
      lock(&self.state).remap(aes);
      self.fit_request = true;
    }
  }

  /// The side panel: the settings while it is open, else a narrow strip with a button.
  fn side_panel(&mut self, ui: &mut egui::Ui) -> PanelRects {
    // The panels borrow the open flag while they animate, so the buttons only record a request.
    let mut open = self.settings_open;
    let mut request = None;
    let mut button = egui::Rect::NOTHING;
    let settings = egui::Panel::left("settings")
      .resizable(true)
      .default_size(SETTINGS_DEFAULT)
      .size_range(SETTINGS_MIN..=SETTINGS_MAX);
    let hidden = egui::Panel::left("settings_hidden")
      .resizable(true)
      .exact_size(SETTINGS_HIDDEN)
      .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(4, 2)));
    let shown = egui::Panel::show_switched(ui, &mut open, hidden, settings, |ui, expanded| {
      button = if expanded {
        self.settings_contents(ui, &mut request)
      } else {
        toggle_button(ui, SHOW_GLYPH, "Show settings", &mut request, true)
      };
      ui.min_rect()
    });
    if let Some(on) = request {
      open = on;
    }
    self.settings_open = open;
    PanelRects {
      outer: shown.response.rect,
      content: shown.inner,
      button,
    }
  }

  /// The expanded settings: a header with the name and a hide button, then the groups
  /// and the status line. Returns the rect of the hide button.
  fn settings_contents(&mut self, ui: &mut egui::Ui, request: &mut Option<bool>) -> egui::Rect {
    let mut button = egui::Rect::NOTHING;
    egui::Sides::new().shrink_left().truncate().show(
      ui,
      |ui| {
        ui.add(egui::Label::new(
          egui::RichText::new(self.name.as_str()).heading(),
        ));
      },
      |ui| button = toggle_button(ui, HIDE_GLYPH, "Hide settings", request, false),
    );
    ui.add_space(4.0);
    // The groups scroll when the window is too short for them; the header stays.
    egui::ScrollArea::vertical()
      .auto_shrink([false, true])
      .show(ui, |ui| self.settings_groups(ui));
    button
  }

  /// The settings groups and the status line. Which groups show depends on the kind of plot.
  fn settings_groups(&mut self, ui: &mut egui::Ui) {
    let kind = self.kind_group(ui);
    self.scale_group(ui, kind);
    let bins = if kind == Kind::Hist {
      self.hist_bins()
    } else {
      0
    };
    match kind {
      Kind::Xy => {
        self.all_series_group(ui);
        self.series_group(ui);
      }
      Kind::Hist => self.histogram_group(ui, bins),
      Kind::ThreeD => {
        self.all_series_group(ui);
        self.series_group(ui);
        self.three_d_group(ui);
      }
    }
    ui.checkbox(&mut self.legend, "Legend");
    if kind != Kind::ThreeD {
      ui.checkbox(&mut self.grid, "Grid");
      self.view_group(ui);
    }

    ui.group(|ui| {
      ui.label(egui::RichText::new("Buffer").strong());
      ui.label("max points / series");
      let response = ui.add(
        egui::DragValue::new(&mut self.max_points)
          .range(0..=usize::MAX)
          .custom_formatter(|v, _| {
            if v == 0.0 {
              "unlimited".to_string()
            } else {
              format!("{v:.0}")
            }
          }),
      );
      if response.changed() {
        lock(&self.state).set_max_points(self.max_points);
      }
    });

    ui.group(|ui| {
      ui.label(egui::RichText::new("Data").strong());
      ui.horizontal_wrapped(|ui| {
        if ui.button("Clear").clicked() {
          lock(&self.state).clear();
        }
        if ui.button("Copy CSV").clicked() {
          let csv = lock(&self.state).to_csv();
          ui.ctx().copy_text(csv);
        }
      });
    });

    let (series, points, skipped) = {
      let st = lock(&self.state);
      (st.series.len(), st.total_points(), st.skipped)
    };
    let mut status = if skipped > 0 {
      format!("{series} series · {points} points · {skipped} skipped")
    } else {
      format!("{series} series · {points} points")
    };
    if let Some((drawn, total)) = self.decimated {
      status = format!("{status} · drawing {drawn} of {total}");
    }
    if kind == Kind::Hist {
      status = format!("{status} · {bins} bins");
    }
    if self.dropped > 0 {
      status = format!("{status} · {} ≤ 0 hidden", self.dropped);
    }
    ui.label(status);
  }

  /// The "Kind" group: what the plot shows. 3D needs z values in every series. Returns the
  /// kind after this frame's choice.
  fn kind_group(&mut self, ui: &mut egui::Ui) -> Kind {
    let (kind, all_z) = {
      let st = lock(&self.state);
      (st.kind, st.all_have_z())
    };
    let mut chosen = kind;
    ui.group(|ui| {
      ui.label(egui::RichText::new("Kind").strong());
      ui.radio_value(&mut chosen, Kind::Xy, "x–y");
      ui.radio_value(&mut chosen, Kind::Hist, "Histogram");
      let three_d = ui
        .add_enabled(all_z, egui::RadioButton::new(chosen == Kind::ThreeD, "3D"))
        .on_disabled_hover_text("every series needs z values");
      if three_d.clicked() && all_z {
        chosen = Kind::ThreeD;
      }
    });
    if chosen != kind {
      let mut st = lock(&self.state);
      st.kind = chosen;
      st.version += 1;
    }
    chosen
  }

  /// The "Scale" group: which axes are logarithmic, and z in 3D only. Toggling an axis refits the
  /// view, whose bounds are in the other scale.
  fn scale_group(&mut self, ui: &mut egui::Ui, kind: Kind) {
    let before = self.log;
    ui.group(|ui| {
      ui.label(egui::RichText::new("Scale").strong());
      if kind == Kind::Hist {
        ui.checkbox(&mut self.log[0], "log x (values)");
        ui.checkbox(&mut self.log[1], "log y (counts)");
      } else {
        ui.checkbox(&mut self.log[0], "log x");
        ui.checkbox(&mut self.log[1], "log y");
      }
      if kind == Kind::ThreeD {
        ui.checkbox(&mut self.log[2], "log z");
      }
    });
    if self.log != before {
      self.fit_request = true;
      // The cursors are in drawn coordinates, which a change of scale makes wrong.
      self.cursors = Cursors::default();
    }
  }

  /// The "All series" group: the geometry of every series without its own, and the marker
  /// and line sizes where they apply.
  fn all_series_group(&mut self, ui: &mut egui::Ui) {
    let (default, points, lines) = {
      let st = lock(&self.state);
      (
        st.default_geom,
        any_drawn(&st, has_points),
        any_drawn(&st, has_lines),
      )
    };
    let mut chosen = None;
    ui.group(|ui| {
      ui.label(egui::RichText::new("All series").strong());
      for geom in GEOMS {
        if ui.radio(default == geom, geom_name(geom)).clicked() {
          chosen = Some(geom);
        }
      }
      ui.add_enabled_ui(points, |ui| {
        slider(ui, "point size", &mut self.point_radius, 0.5..=10.0);
      });
      ui.add_enabled_ui(lines, |ui| {
        slider(ui, "line width", &mut self.line_width, 0.5..=8.0);
      });
    });
    // Choosing one applies it to every series, so the series' own choices are dropped.
    if let Some(geom) = chosen {
      let mut st = lock(&self.state);
      st.default_geom = geom;
      st.geoms.clear();
      st.version += 1;
    }
  }

  /// The "Series" group: a row per series, with its colour, its name and its geometry.
  fn series_group(&mut self, ui: &mut egui::Ui) {
    let rows: Vec<(String, Geom)> = {
      let st = lock(&self.state);
      st.series
        .iter()
        .map(|s| (s.name.clone(), st.geom_of(&s.name)))
        .collect()
    };
    ui.group(|ui| {
      ui.label(egui::RichText::new("Series").strong());
      if rows.is_empty() {
        ui.label(egui::RichText::new("none yet").weak());
      }
      for (i, (name, geom)) in rows.iter().enumerate() {
        let mut chosen = *geom;
        egui::Sides::new().shrink_left().truncate().show(
          ui,
          |ui| {
            let (swatch, _) =
              ui.allocate_exact_size(egui::Vec2::splat(SWATCH), egui::Sense::hover());
            ui.painter()
              .rect_filled(swatch, egui::CornerRadius::same(2), palette(i));
            ui.add(egui::Label::new(name.as_str()).truncate());
          },
          |ui| {
            egui::ComboBox::from_id_salt(("series geometry", name))
              .width(GEOM_BOX)
              .selected_text(geom_name(chosen))
              .show_ui(ui, |ui| {
                for geom in GEOMS {
                  ui.selectable_value(&mut chosen, geom, geom_name(geom));
                }
              });
          },
        );
        if chosen != *geom {
          let mut st = lock(&self.state);
          st.geoms.insert(name.clone(), chosen);
          st.version += 1;
        }
      }
    });
  }

  /// The "Histogram" group: the bin rule, the bar layout, the bar height
  /// (count, density or probability) and the number of bins.
  fn histogram_group(&mut self, ui: &mut egui::Ui, bins: usize) {
    ui.group(|ui| {
      ui.label(egui::RichText::new("Histogram").strong());
      ui.label(egui::RichText::new("Bins").small().weak());
      ui.radio_value(&mut self.bin_rule, BinRule::Sturges, "Sturges");
      ui.radio_value(&mut self.bin_rule, BinRule::Scott, "Scott");
      ui.label(egui::RichText::new("Bars").small().weak());
      ui.radio_value(&mut self.hist_layout, HistLayout::Side, "side by side");
      ui.radio_value(&mut self.hist_layout, HistLayout::Stack, "stacked");
      ui.label(egui::RichText::new("Height").small().weak());
      for height in [Height::Count, Height::Density, Height::Probability] {
        ui.radio_value(&mut self.hist_height, height, height.label());
      }
      ui.label(format!("{bins} bins"));
    });
  }

  /// The "3D" group: the projection and the camera reset, with the mouse controls as a hint.
  fn three_d_group(&mut self, ui: &mut egui::Ui) {
    ui.group(|ui| {
      ui.label(egui::RichText::new("3D").strong());
      ui.checkbox(&mut self.view3d.perspective, "Perspective");
      if ui.button("Reset view").clicked() {
        self.view3d.reset_camera();
      }
      ui.label(
        egui::RichText::new("drag: rotate · scroll: zoom · double-click: reset")
          .small()
          .weak(),
      );
    });
  }

  /// The "View" group: follow the data or fit the axes to it, and how to pan and zoom.
  fn view_group(&mut self, ui: &mut egui::Ui) {
    ui.group(|ui| {
      ui.label(egui::RichText::new("View").strong());
      let mut follow = self.follow;
      if ui.checkbox(&mut follow, "Follow").changed() {
        self.follow = follow;
        self.follow_request = Some(follow);
      }
      if ui.button("Fit").clicked() {
        self.fit_request = true;
      }
      ui.label(
        egui::RichText::new(
          "drag/scroll: pan · ⌘/Ctrl+scroll: zoom · right-drag: box zoom · double-click: fit · space: stop/run",
        )
        .small()
        .weak(),
      );
    });
  }

  /// Number of bins of the histogram of the data, 0 with no values. Refreshes the caches.
  fn hist_bins(&mut self) -> usize {
    let state = Arc::clone(&self.state);
    let st = lock_contiguous(&state);
    // The values are the y of the data, so the mapping of the histogram is on y.
    let (series, _, _) = mapped_series(&mut self.log_cache, &st, [false, self.log[0]]);
    cached_histogram(
      &mut self.hist_cache,
      self.bin_rule,
      self.log[0],
      &st,
      series,
    )
    .map_or(0, Histogram::bins)
  }

  /// The central view, of the plot's kind.
  fn plot(&mut self, ui: &mut egui::Ui) {
    // One lock for the whole frame; network threads hold it only briefly.
    let state = Arc::clone(&self.state);
    let st = lock_contiguous(&state);
    // A request from the panel is applied inside the plot, which then reports the follow state.
    let fit = std::mem::take(&mut self.fit_request);
    let toggle = self.follow_request.take();
    let request = if fit { Some(true) } else { toggle };
    if let Some(on) = request {
      self.cursors.stopped = !on;
    }
    match st.kind {
      Kind::Xy => self.xy_plot(ui, &st, request),
      Kind::Hist => self.hist_plot(ui, &st, request),
      Kind::ThreeD => self.three_d_plot(ui, &st),
    }
  }

  /// The x–y plot, each series with its own geometry. On a log axis the values are drawn in log10.
  fn xy_plot(&mut self, ui: &mut egui::Ui, st: &PlotState, request: Option<bool>) {
    let (radius, width) = (self.point_radius, self.line_width);
    let (legend, grid, corner) = (self.legend, self.grid, self.legend_corner);
    let [log_x, log_y, _] = self.log;
    let (series, starts, dropped) = mapped_series(&mut self.log_cache, st, [log_x, log_y]);
    let name = &self.name;
    let total = st.total_points();
    let mut follow: Option<bool> = None;
    let mut decimated: Option<(usize, usize)> = None;
    let mut plot_response = None;
    let mut frozen = None;
    // The copy menu shows the values that the hover label would, so the label waits for it.
    let menu_open = egui::Popup::is_id_open(ui.ctx(), copy_menu_id());

    // A press on a cursor grabs it, and the held button moves it. The transform is last frame's,
    // which is the one the pointer was on.
    let plot_id = egui::Id::new(XY_PLOT_ID);
    let last = egui_plot::PlotMemory::load(ui.ctx(), plot_id).map(|m| m.transform());
    let (pressed, down, pointer) = ui.input(|i| {
      (
        i.pointer.primary_pressed(),
        i.pointer.primary_down(),
        i.pointer.interact_pos(),
      )
    });
    if !down {
      self.cursors.dragging = None;
    }
    // The pointer shape over a line, set after the plot, whose own shape it replaces.
    let mut icon = None;
    if let (Some(t), Some(p)) = (&last, pointer) {
      let inside = t.frame().contains(p);
      let over = (inside && !menu_open)
        .then(|| grab_line(&self.cursors, t, p))
        .flatten();
      // A press on the copy menu, drawn over the plot, grabs nothing.
      if pressed {
        self.cursors.dragging = over;
      }
      match self.cursors.dragging {
        Some(Grab::Cursor(i)) => {
          if let Some(c) = &mut self.cursors.at[i] {
            c[0] = view_fraction(t.frame(), p.x).clamp(0.0, 1.0);
          }
        }
        Some(Grab::Level) => {
          if let Some(c) = &mut self.cursors.at[0] {
            c[1] = t.value_from_position(p).y;
          }
        }
        None => {}
      }
      icon = self.cursors.dragging.or(over).map(Grab::icon);
    }
    let dragging = self.cursors.dragging.is_some();
    let triggered = self.cursors.trigger.is_some();
    // The locals the plot closure works on: it cannot borrow self.
    let cursors_at = self.cursors.at;
    let trigger = self.cursors.trigger.clone();
    // With cursors placed, their legend replaces the egui one.
    let custom = legend && cursors_at.iter().any(Option::is_some);
    let mut waiting = false;
    let stopped = self.cursors.stopped;

    egui::CentralPanel::default().show(ui, |ui| {
      // The data point the hover snaps to in this frame: the formatter runs only while hovering.
      let snapped = RefCell::new(None);
      let snapped_ref = &snapped;
      let mut plot = Plot::new(XY_PLOT_ID)
        .id(egui::Id::new(XY_PLOT_ID))
        .show_grid(grid)
        // A drag over a cursor moves the cursor, and a trigger holds the x of the view.
        .allow_drag([!dragging && !triggered, !dragging])
        .label_formatter(move |pos| {
          *snapped_ref.borrow_mut() = match pos {
            HoverPosition::NearDataPoint {
              plot_name,
              position,
              ..
            } => Some((plot_name.to_string(), [position.x, position.y])),
            HoverPosition::Elsewhere { .. } => None,
          };
          (!menu_open).then(|| hover_text(pos, [log_x, log_y]))
        });
      if legend && !custom {
        plot = plot.legend(Legend::default().position(corner));
      }
      if log_x {
        plot = plot
          .x_grid_spacer(log_grid)
          .x_axis_formatter(log_axis_label);
      }
      if log_y {
        plot = plot
          .y_grid_spacer(log_grid)
          .y_axis_formatter(log_axis_label);
      }
      let x_title = axis_title(&st.x_label, log_x);
      if !x_title.is_empty() {
        plot = plot.x_axis_label(x_title);
      }
      let y_title = axis_title(&st.y_label, log_y);
      if !y_title.is_empty() {
        plot = plot.y_axis_label(y_title);
      }

      let response = plot.show(ui, |plot_ui| {
        // A request from the panel is applied first, so this frame already
        // decimates for the new view.
        let auto = apply_follow(plot_ui, request);
        let view = plot_ui.plot_bounds();
        let (mut min, mut max) = (view.min(), view.max());
        // With a trigger, the view moves so that the latest crossing lies at the x of C1, and
        // its right side stays filled with data. Without a crossing, or stopped, the view holds.
        if !stopped
          && let Some(t) = &trigger
          && let Some([f, level]) = cursors_at[0]
          && let Some(s) = series.iter().find(|s| s.name == t.series && s.sorted)
        {
          let pts = s.points.as_slices().0;
          let w = max[0] - min[0];
          let a = f * w;
          let last_x = pts.last().map_or(f64::NEG_INFINITY, |p| p.x);
          if let Some(tx) = crossing(pts, level, t.edge, last_x - (w - a)) {
            let x0 = tx - a;
            plot_ui.set_plot_bounds_x(x0..=x0 + w);
            (min[0], max[0]) = (x0, x0 + w);
          } else {
            // A following view is wider than its data, so no window fits: hold it until zoomed.
            if auto.x {
              plot_ui.set_plot_bounds_x(min[0]..=max[0]);
            }
            waiting = true;
          }
        }
        // Decimation keeps to the view the trigger sets, so it does not use the data extent.
        let mut decimate = auto;
        if trigger.is_some() {
          decimate.x = false;
        }
        // One line bucket per physical pixel column; one point per cell of
        // `radius` points, about the area a marker covers.
        let ppp = plot_ui.ctx().pixels_per_point();
        let frame = plot_ui.transform().frame();
        let columns = (frame.width() * ppp).round().max(1.0) as usize;
        let cell = radius.max(1.0);
        let cols = (frame.width() / cell).round().max(1.0) as usize;
        let rows = (frame.height() / cell).round().max(1.0) as usize;

        let big = |s: &Series| s.points.len() > LOD_MIN;
        let as_line = |s: &Series| has_lines(st.geom_of(&s.name));
        let as_points = |s: &Series| has_points(st.geom_of(&s.name));
        // Plot units per screen point, for the line of a large unsorted series.
        let unit = [
          (max[0] - min[0]) / f64::from(frame.width().max(1.0)),
          (max[1] - min[1]) / f64::from(frame.height().max(1.0)),
        ];

        // Per series, the marks drawn for it (line points or markers, whichever more).
        let mut marks = vec![0; series.len()];
        let mut any_decimated = false;
        // Lines first, so that the points of every series are drawn on top.
        // A line and the points of a series share a name and an id (the
        // default), so the legend shows one entry for both.
        // On a log axis, points with no place on it split a line into runs, drawn as separate
        // lines (same name, so still one legend entry) so that no line bridges the gap.
        for (i, s) in series.iter().enumerate().filter(|(_, s)| as_line(s)) {
          let pts = s.points.as_slices().0;
          let range = big(s).then(|| decimation_range(pts, s.sorted, decimate, min, max));
          for run in runs(pts, starts.get(i).map_or(&[], Vec::as_slice)) {
            let line = match range {
              Some([x0, x1, _, _]) => {
                // M4 needs x order; an unsorted line is thinned in data order instead.
                let kept = if s.sorted {
                  decimate_line(run, x0, x1, columns)
                } else {
                  decimate_path(run, unit, MIN_PATH_GAP)
                };
                any_decimated = true;
                marks[i] += kept.len();
                Line::new(s.name.as_str(), PlotPoints::Owned(kept))
              }
              None => {
                marks[i] += run.len();
                Line::new(s.name.as_str(), PlotPoints::Borrowed(run))
              }
            };
            plot_ui.line(line.color(palette(i)).width(width));
          }
        }
        for (i, s) in series.iter().enumerate().filter(|(_, s)| as_points(s)) {
          let pts = s.points.as_slices().0;
          let points = if big(s) {
            let [x0, x1, y0, y1] = decimation_range(pts, s.sorted, decimate, min, max);
            let kept = decimate_points(pts, x0, x1, y0, y1, cols, rows);
            any_decimated = true;
            marks[i] = marks[i].max(kept.len());
            PlotPoints::Owned(kept)
          } else {
            marks[i] = marks[i].max(pts.len());
            PlotPoints::Borrowed(pts)
          };
          let points = Points::new(s.name.as_str(), points)
            .color(palette(i))
            .radius(radius);
          plot_ui.points(points);
        }
        if let (Some(_), Some([_, level])) = (&trigger, cursors_at[0]) {
          plot_ui.hline(
            egui_plot::HLine::new("", level)
              .id(egui::Id::new("complot_level"))
              .color(CURSOR_COLORS[0])
              .width(CURSOR_WIDTH)
              .style(egui_plot::LineStyle::dashed_loose())
              .allow_hover(false),
          );
        }
        let drawn: usize = marks.iter().sum();
        follow = Some(auto.any());
        decimated = any_decimated.then_some((drawn, total));
      });

      if total == 0 {
        paint_waiting(ui, response.response.rect, st, name);
      }
      // The cursor lines are painted on screen, so that they stay put while the view moves.
      let frame = *response.transform.frame();
      for (i, c) in cursors_at.iter().enumerate() {
        if let Some([f, _]) = *c {
          let x = frame.left() + f as f32 * frame.width();
          ui.painter_at(frame).extend(egui::Shape::dashed_line(
            &[egui::pos2(x, frame.top()), egui::pos2(x, frame.bottom())],
            egui::Stroke::new(CURSOR_WIDTH, CURSOR_COLORS[i]),
            6.0,
            4.0,
          ));
        }
      }
      if let Some(icon) = icon {
        ui.ctx().set_cursor_icon(icon);
      }
      if custom {
        let cursors = Cursors {
          at: cursors_in_view(cursors_at, &response.transform),
          trigger: trigger.clone(),
          dragging: None,
          waiting,
          stopped,
        };
        let rows = legend_rows(&cursors, series, [log_x, log_y]);
        cursor_legend(ui, *response.transform.frame(), corner, &rows, plot_id);
      }
      if let Some(at) = right_click_at(ui, &response.response) {
        frozen = Some(copy_snapshot(
          &response,
          at,
          st,
          snapped.take(),
          [log_x, log_y],
        ));
      }
      plot_response = Some(response.response);
    });

    self.cursors.waiting = waiting;
    if let Some(response) = &plot_response {
      self.update_copy_menu(response, frozen, true);
    }
    if let Some(on) = follow {
      self.follow = on;
    }
    self.set_decimated(ui, decimated);
    self.set_dropped(ui, dropped);
  }

  /// The histogram: one bar chart per series, over bins shared by all of them. Log values are
  /// binned in log10, and log counts are drawn as log10 heights.
  fn hist_plot(&mut self, ui: &mut egui::Ui, st: &PlotState, request: Option<bool>) {
    let [log_x, log_y, _] = self.log;
    let (layout, height) = (self.hist_layout, self.hist_height);
    // The values are the y of the data, so the mapping of the histogram is on y.
    let (series, _, dropped) = mapped_series(&mut self.log_cache, st, [false, log_x]);
    let charts = match cached_histogram(&mut self.hist_cache, self.bin_rule, log_x, st, series) {
      Some(h) => bar_charts(h, layout, height, &st.series, log_y),
      None => Vec::new(),
    };
    let (legend, grid, corner) = (self.legend, self.grid, self.legend_corner);
    let name = &self.name;
    let total = st.total_points();
    let x_label = if st.y_label.is_empty() {
      "value"
    } else {
      st.y_label.as_str()
    };
    let x_title = axis_title(x_label, log_x);
    let y_title = axis_title(height.label(), log_y);
    let mut follow: Option<bool> = None;
    let mut plot_response = None;
    let mut frozen = None;
    let menu_open = egui::Popup::is_id_open(ui.ctx(), copy_menu_id());

    egui::CentralPanel::default().show(ui, |ui| {
      let mut plot = Plot::new(HIST_PLOT_ID)
        .id(egui::Id::new(HIST_PLOT_ID))
        .show_grid(grid)
        .x_axis_label(x_title)
        .y_axis_label(y_title)
        .label_formatter(move |pos| (!menu_open).then(|| hover_text(pos, [log_x, log_y])));
      if log_x {
        plot = plot
          .x_grid_spacer(log_grid)
          .x_axis_formatter(log_axis_label);
      }
      if log_y {
        plot = plot
          .y_grid_spacer(log_grid)
          .y_axis_formatter(log_axis_label);
      }
      if legend {
        plot = plot.legend(Legend::default().position(corner));
      }
      let response = plot.show(ui, |plot_ui| {
        follow = Some(apply_follow(plot_ui, request).any());
        for chart in charts {
          plot_ui.bar_chart(chart);
        }
      });

      if total == 0 {
        paint_waiting(ui, response.response.rect, st, name);
      }
      if let Some(at) = right_click_at(ui, &response.response) {
        frozen = Some(copy_snapshot(&response, at, st, None, [log_x, log_y]));
      }
      plot_response = Some(response.response);
    });

    if let Some(response) = &plot_response {
      self.update_copy_menu(response, frozen, false);
    }
    if let Some(on) = follow {
      self.follow = on;
    }
    self.set_decimated(ui, None);
    self.set_dropped(ui, dropped);
  }

  /// The 3D view of the series that have z values. Each series is drawn with its geometry.
  fn three_d_plot(&mut self, ui: &mut egui::Ui, st: &PlotState) {
    // The copy menu is for the x–y and histogram plots, so it closes here.
    egui::Popup::close_id(ui.ctx(), copy_menu_id());
    self.view3d.point_radius = self.point_radius;
    self.view3d.line_width = self.line_width;
    self.view3d.legend = self.legend;
    self.view3d.log = self.log;
    let series: Vec<Series3d<'_>> = st
      .series
      .iter()
      .enumerate()
      .filter_map(|(i, s)| {
        let z = s.z.as_ref()?.as_slices().0;
        let geom = st.geom_of(&s.name);
        Some(Series3d {
          name: s.name.as_str(),
          xy: s.points.as_slices().0,
          z,
          color: palette(i),
          lines: has_lines(geom),
          points: has_points(geom),
        })
      })
      .collect();
    let labels = [
      st.x_label.as_str(),
      st.y_label.as_str(),
      st.z_label.as_str(),
    ];
    let empty = st.total_points() == 0;
    let mut decimated: Option<(usize, usize)> = None;
    let mut dropped = 0;

    egui::CentralPanel::default().show(ui, |ui| {
      let drawn = self.view3d.show(ui, &series, labels);
      if drawn.marks < drawn.total {
        decimated = Some((drawn.marks, drawn.total));
      }
      dropped = drawn.dropped;
      if empty {
        paint_waiting(ui, drawn.response.rect, st, &self.name);
      }
    });
    self.set_decimated(ui, decimated);
    self.set_dropped(ui, dropped);
  }

  /// Stores the decimation status for the settings of the next frame. The settings of this frame
  /// are already drawn, so a changed status asks for another frame.
  fn set_decimated(&mut self, ui: &egui::Ui, decimated: Option<(usize, usize)>) {
    if self.decimated != decimated {
      ui.ctx().request_repaint();
    }
    self.decimated = decimated;
  }

  /// Stores the points left out for a log axis, for the status line of the next frame. As with
  /// [`Self::set_decimated`], a changed count asks for another frame.
  fn set_dropped(&mut self, ui: &egui::Ui, dropped: usize) {
    if self.dropped != dropped {
      ui.ctx().request_repaint();
    }
    self.dropped = dropped;
  }

  /// Freezes the copy menu on the right click that gave `frozen`, then shows it over the plot
  /// `response` while it is open. A copy puts its text on the clipboard and starts the note.
  /// `xy` is set by the x–y plot, whose menu also edits the cursors.
  fn update_copy_menu(&mut self, response: &egui::Response, frozen: Option<CopyMenu>, xy: bool) {
    let open = frozen.is_some();
    if let Some(menu) = frozen {
      self.copy_menu = Some(menu);
    }
    let Some(menu) = &self.copy_menu else {
      return;
    };
    if let Some(text) = copy_menu_items(
      response,
      menu,
      open,
      &mut self.legend,
      &mut self.legend_corner,
      xy.then_some(&mut self.cursors),
    ) {
      self.copy_note = Some(CopyNote {
        at: menu.at,
        text: format!("Copied {text}"),
        since: response.ctx.input(|i| i.time),
      });
      response.ctx.copy_text(text);
    }
  }

  /// Shows the note of the last copy by the menu, until [`COPY_NOTE_SECS`] have passed. While it
  /// shows, a repaint is requested for the moment it goes.
  fn show_copy_note(&mut self, ctx: &egui::Context) {
    let Some(note) = &self.copy_note else {
      return;
    };
    let left = COPY_NOTE_SECS - (ctx.input(|i| i.time) - note.since);
    if left <= 0.0 {
      self.copy_note = None;
      return;
    }
    ctx.request_repaint_after(Duration::from_secs_f64(left));
    let style = ctx.global_style();
    egui::Area::new(egui::Id::new("complot_copy_note"))
      .order(egui::Order::Tooltip)
      .pivot(egui::Align2::LEFT_BOTTOM)
      .fixed_pos(note.at + egui::vec2(4.0, -4.0))
      .interactable(false)
      .show(ctx, |ui| {
        egui::Frame::popup(&style).show(ui, |ui| ui.label(note.text.as_str()));
      });
  }
}

impl eframe::App for PlotApp {
  fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
    let st = lock(&self.state);
    if st.close_requested {
      ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
    if let Some(title) = &st.title
      && self.applied_title.as_ref() != Some(title)
    {
      ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("complot — {title}")));
      self.applied_title = Some(title.clone());
    }
  }

  fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
    self.draw(ui);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::model::{Aes, Chunk, PlotType};
  use egui_plot::{PlotMemory, PlotTransform};

  /// Time between frames, as at 60 Hz. Animations run on this clock.
  const FRAME_TIME: f64 = 1.0 / 60.0;

  /// Size of the screen the panel is drawn in.
  const SCREEN: egui::Vec2 = egui::vec2(900.0, 560.0);

  /// A screen tall enough for the status line, which lies below the settings groups at the
  /// default height.
  const TALL: egui::Vec2 = egui::vec2(900.0, 760.0);

  /// Too long for the header, which must be shortened rather than overflow.
  const LONG_NAME: &str = "a_plot_name_much_too_long_for_the_settings_header";

  /// Tolerance of the layout checks.
  const EPS: f64 = 1e-9;

  /// A context and a plot with some data, so that the status line has content.
  fn setup(name: &str) -> (egui::Context, PlotApp) {
    let state = Arc::new(Mutex::new(PlotState::new()));
    {
      let mut st = lock(&state);
      for i in 0..50 {
        st.push_point("sine", None, (i as f64 * 0.1).sin(), None)
          .unwrap();
      }
    }
    (egui::Context::default(), PlotApp::new(name, state))
  }

  /// A context and a plot named `t`, with `fill` applied to its state first.
  fn app_with(fill: impl FnOnce(&mut PlotState)) -> (egui::Context, PlotApp) {
    let state = Arc::new(Mutex::new(PlotState::new()));
    fill(&mut lock(&state));
    (egui::Context::default(), PlotApp::new("t", state))
  }

  /// Raw input for one frame, on a screen of `screen` points, with `events`.
  fn raw_input(
    ctx: &egui::Context,
    screen: egui::Vec2,
    events: Vec<egui::Event>,
  ) -> egui::RawInput {
    egui::RawInput {
      screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
      time: Some(ctx.input(|i| i.time) + FRAME_TIME),
      predicted_dt: FRAME_TIME as f32,
      events,
      ..Default::default()
    }
  }

  /// Runs one frame that draws only the settings panel, with `events` as input. Returns the
  /// rects of the panel and the output of the frame.
  fn panel_frame(
    ctx: &egui::Context,
    app: &mut PlotApp,
    events: Vec<egui::Event>,
    screen: egui::Vec2,
  ) -> (PanelRects, egui::FullOutput) {
    let mut rects = None;
    let mut output = ctx.run_ui(raw_input(ctx, screen, events), |ui| {
      rects = Some(app.side_panel(ui));
    });
    // No renderer here, so the texture uploads are dropped unused.
    output.textures_delta.clear();
    (rects.expect("the frame drew the panel"), output)
  }

  /// Runs one frame that draws only the settings panel, with `events` as input.
  fn frame(ctx: &egui::Context, app: &mut PlotApp, events: Vec<egui::Event>) -> PanelRects {
    frame_in(ctx, app, events, SCREEN)
  }

  /// Like [`frame`], on a screen of the given size.
  fn frame_in(
    ctx: &egui::Context,
    app: &mut PlotApp,
    events: Vec<egui::Event>,
    screen: egui::Vec2,
  ) -> PanelRects {
    panel_frame(ctx, app, events, screen).0
  }

  /// Runs `frames` frames without input, so that layout and animations settle.
  fn settle(ctx: &egui::Context, app: &mut PlotApp, frames: usize) -> PanelRects {
    let mut rects = frame(ctx, app, Vec::new());
    for _ in 1..frames {
      rects = frame(ctx, app, Vec::new());
    }
    rects
  }

  /// Runs five frames without input and returns the output of the last, for its layout.
  fn settled_output(ctx: &egui::Context, app: &mut PlotApp) -> egui::FullOutput {
    let mut output = panel_frame(ctx, app, Vec::new(), SCREEN).1;
    for _ in 1..5 {
      output = panel_frame(ctx, app, Vec::new(), SCREEN).1;
    }
    output
  }

  /// Runs one frame of the whole window, plot included, with `events` as input.
  fn whole_frame(
    ctx: &egui::Context,
    app: &mut PlotApp,
    events: Vec<egui::Event>,
  ) -> egui::FullOutput {
    whole_frame_in(ctx, app, events, SCREEN)
  }

  /// Like [`whole_frame`], on a screen of the given size.
  fn whole_frame_in(
    ctx: &egui::Context,
    app: &mut PlotApp,
    events: Vec<egui::Event>,
    screen: egui::Vec2,
  ) -> egui::FullOutput {
    let mut output = ctx.run_ui(raw_input(ctx, screen, events), |ui| app.draw(ui));
    // No renderer here, so the texture uploads are dropped unused.
    output.textures_delta.clear();
    output
  }

  /// Every text of `output` with its bounding rect, in paint order.
  fn texts(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
    fn collect(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
      match shape {
        egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.visual_bounding_rect())),
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
        _ => {}
      }
    }
    let mut out = Vec::new();
    for clipped in &output.shapes {
      collect(&clipped.shape, &mut out);
    }
    out
  }

  /// Centre of the first text of `output` that reads `text`.
  fn text_at(output: &egui::FullOutput, text: &str) -> egui::Pos2 {
    texts(output)
      .into_iter()
      .find(|(t, _)| t == text)
      .unwrap_or_else(|| panic!("no text '{text}' on screen"))
      .1
      .center()
  }

  /// Centre of the last text of `output` that reads `text`: a popup is painted over the rest, so
  /// its items come last.
  fn text_on_top_at(output: &egui::FullOutput, text: &str) -> egui::Pos2 {
    texts(output)
      .into_iter()
      .rfind(|(t, _)| t == text)
      .unwrap_or_else(|| panic!("no text '{text}' on screen"))
      .1
      .center()
  }

  /// The texts of `output` that start with `prefix`.
  fn texts_starting(output: &egui::FullOutput, prefix: &str) -> Vec<String> {
    texts(output)
      .into_iter()
      .map(|(t, _)| t)
      .filter(|t| t.starts_with(prefix))
      .collect()
  }

  /// Centre of the first text of `output` that starts with `prefix`.
  fn text_starting_at(output: &egui::FullOutput, prefix: &str) -> egui::Pos2 {
    texts(output)
      .into_iter()
      .find(|(t, _)| t.starts_with(prefix))
      .unwrap_or_else(|| panic!("no text starting '{prefix}' on screen"))
      .1
      .center()
  }

  /// The texts put on the clipboard by `output`.
  fn copied(output: &egui::FullOutput) -> Vec<String> {
    output
      .platform_output
      .commands
      .iter()
      .filter_map(|c| match c {
        egui::OutputCommand::CopyText(text) => Some(text.clone()),
        _ => None,
      })
      .collect()
  }

  /// The two numbers of a copied "x,y".
  fn parse_pair(text: &str) -> (f64, f64) {
    let (x, y) = text
      .split_once(',')
      .unwrap_or_else(|| panic!("'{text}' is not x,y"));
    (
      x.parse()
        .unwrap_or_else(|_| panic!("'{x}' is not a number")),
      y.parse()
        .unwrap_or_else(|_| panic!("'{y}' is not a number")),
    )
  }

  /// The transform of the plot `id`, as its last frame drew it.
  fn plot_transform(ctx: &egui::Context, id: &str) -> PlotTransform {
    PlotMemory::load(ctx, egui::Id::new(id))
      .expect("the plot was drawn")
      .transform()
  }

  /// A context and a plot fed the CSV `lines` with the window's own mapping.
  fn csv_app(lines: &[&str]) -> (egui::Context, PlotApp) {
    app_with(|st| {
      let mut chunk = Chunk::new();
      for line in lines {
        let _ = chunk.ingest(st, line);
      }
    })
  }

  /// Runs `frames` frames of the whole window without input, and returns the output of the last.
  fn whole_settled(ctx: &egui::Context, app: &mut PlotApp, frames: usize) -> egui::FullOutput {
    let mut output = whole_frame(ctx, app, Vec::new());
    for _ in 1..frames {
      output = whole_frame(ctx, app, Vec::new());
    }
    output
  }

  /// Clicks `button` at `pos` on the whole window: hovers there, then presses and releases.
  /// Returns the output of the frame of the release, where the click registers.
  fn click_in(
    ctx: &egui::Context,
    app: &mut PlotApp,
    pos: egui::Pos2,
    button: egui::PointerButton,
  ) -> egui::FullOutput {
    whole_frame(ctx, app, vec![pointer_moved(pos)]);
    whole_frame(
      ctx,
      app,
      vec![pointer_moved(pos), button_event(button, pos, true)],
    );
    whole_frame(ctx, app, vec![button_event(button, pos, false)])
  }

  /// Runs one frame of the whole window at 2 pixels per point, with `events`. Its textures go to
  /// `renderer`, so that a later frame can be rendered; rendering is slow, so frames are not.
  fn frame_at_2x(
    ctx: &egui::Context,
    renderer: &mut crate::snapshot::Renderer,
    app: &mut PlotApp,
    events: Vec<egui::Event>,
  ) -> egui::FullOutput {
    let viewport = egui::ViewportInfo {
      native_pixels_per_point: Some(2.0),
      ..Default::default()
    };
    let input = egui::RawInput {
      viewports: std::iter::once((egui::ViewportId::ROOT, viewport)).collect(),
      screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
      time: Some(ctx.input(|i| i.time) + FRAME_TIME),
      predicted_dt: FRAME_TIME as f32,
      events,
      ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| app.draw(ui));
    renderer.update(&output.textures_delta);
    output.textures_delta.clear();
    output
  }

  /// A context and an x–y plot of series "a", with (0.1, 0.987) among its points, drawn for a
  /// few frames so that its transform is known.
  fn snapped_app() -> (egui::Context, PlotApp) {
    let (ctx, mut app) = app_with(|st| {
      for (x, y) in [(0.0, 0.0), (0.1, 0.987), (0.5, 0.3), (1.0, 1.0)] {
        st.push_point("a", Some(x), y, None).unwrap();
      }
    });
    whole_settled(&ctx, &mut app, 3);
    (ctx, app)
  }

  fn pointer_moved(pos: egui::Pos2) -> egui::Event {
    egui::Event::PointerMoved(pos)
  }

  /// A press or a release of `button` at `pos`.
  fn button_event(button: egui::PointerButton, pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
      pos,
      button,
      pressed,
      modifiers: egui::Modifiers::NONE,
    }
  }

  /// A press or a release of the primary button at `pos`.
  fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    button_event(egui::PointerButton::Primary, pos, pressed)
  }

  /// Clicks at `pos`. The pointer hovers there first, so the widget under it is known.
  fn click(ctx: &egui::Context, app: &mut PlotApp, pos: egui::Pos2) {
    frame(ctx, app, vec![pointer_moved(pos)]);
    frame(
      ctx,
      app,
      vec![pointer_moved(pos), pointer_button(pos, true)],
    );
    frame(ctx, app, vec![pointer_button(pos, false)]);
  }

  /// Drags the right edge of the panel shown by `from` to `x`, in steps, then releases it.
  fn drag_edge(ctx: &egui::Context, app: &mut PlotApp, from: PanelRects, x: f32) -> PanelRects {
    let y = from.outer.center().y;
    let start = egui::pos2(from.outer.max.x, y);
    let end = egui::pos2(x, y);
    frame(ctx, app, vec![pointer_moved(start)]);
    frame(
      ctx,
      app,
      vec![pointer_moved(start), pointer_button(start, true)],
    );
    const STEPS: usize = 10;
    for i in 1..=STEPS {
      let t = i as f32 / STEPS as f32;
      let pos = egui::pos2(start.x + (end.x - start.x) * t, y);
      frame(ctx, app, vec![pointer_moved(pos)]);
    }
    frame(ctx, app, vec![pointer_button(end, false)]);
    settle(ctx, app, 30)
  }

  /// Asserts that the content and the button lie inside the panel, up to half a pixel.
  fn assert_fits(r: PanelRects) {
    let outer = r.outer.expand(0.5);
    assert!(
      outer.contains_rect(r.content),
      "content {:?} overflows panel {:?}",
      r.content,
      r.outer
    );
    assert!(
      outer.contains_rect(r.button),
      "button {:?} overflows panel {:?}",
      r.button,
      r.outer
    );
  }

  /// Asserts that the panel is `width` wide, up to a pixel.
  fn assert_width(r: PanelRects, width: f32) {
    assert!(
      (r.outer.width() - width).abs() <= 1.0,
      "panel is {} wide, expected {width}",
      r.outer.width()
    );
  }

  /// Widest values: the largest slider values, the largest buffer limit and every axis on a
  /// log scale, so that the Scale group is drawn in full.
  fn widest(app: &mut PlotApp) {
    app.point_radius = 10.0;
    app.line_width = 8.0;
    app.max_points = usize::MAX;
    app.log = [true; 3];
  }

  /// Asserts that bars match `want`, each as (argument, width, base, height), up to `EPS`.
  fn assert_bars(got: &[(f64, f64, f64, f64)], want: &[(f64, f64, f64, f64)]) {
    assert_eq!(got.len(), want.len(), "{got:?} is not {want:?}");
    for (g, w) in got.iter().zip(want) {
      let close = [g.0 - w.0, g.1 - w.1, g.2 - w.2, g.3 - w.3]
        .iter()
        .all(|d| d.abs() < EPS);
      assert!(close, "{g:?} is not {w:?}");
    }
  }

  /// Points of the Lorenz attractor as (x, y, z), from RK4 steps of 0.01.
  fn lorenz(n: usize) -> Vec<(f64, f64, f64)> {
    let rhs = |[x, y, z]: [f64; 3]| [10.0 * (y - x), x * (28.0 - z) - y, x * y - 8.0 / 3.0 * z];
    let advance =
      |s: [f64; 3], k: [f64; 3], h: f64| [s[0] + h * k[0], s[1] + h * k[1], s[2] + h * k[2]];
    let h = 0.01;
    let mut s = [1.0, 1.0, 1.0];
    (0..n)
      .map(|_| {
        let k1 = rhs(s);
        let k2 = rhs(advance(s, k1, h / 2.0));
        let k3 = rhs(advance(s, k2, h / 2.0));
        let k4 = rhs(advance(s, k3, h));
        for (i, v) in s.iter_mut().enumerate() {
          *v += h / 6.0 * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]);
        }
        (s[0], s[1], s[2])
      })
      .collect()
  }

  #[test]
  fn fits_in_a_window_of_minimum_height() {
    let (ctx, mut app) = setup(LONG_NAME);
    let short = egui::vec2(SCREEN.x, 320.0);
    let mut r = frame_in(&ctx, &mut app, Vec::new(), short);
    for _ in 0..5 {
      r = frame_in(&ctx, &mut app, Vec::new(), short);
    }
    assert!(r.outer.height() <= 320.5);
    assert_fits(r);
  }

  #[test]
  fn settings_open_by_default() {
    assert!(setup("t").1.settings_open);
  }

  #[test]
  fn fits_at_default_width() {
    let (ctx, mut app) = setup("t");
    let r = settle(&ctx, &mut app, 5);
    assert_width(r, SETTINGS_DEFAULT);
    assert_fits(r);
  }

  #[test]
  fn drag_below_minimum_stops_at_minimum() {
    let (ctx, mut app) = setup("t");
    let r = settle(&ctx, &mut app, 5);
    let r = drag_edge(&ctx, &mut app, r, 120.0);
    assert_width(r, SETTINGS_MIN);
    assert!(
      app.settings_open,
      "dragging below the minimum must not hide the panel"
    );
    assert_fits(r);
  }

  #[test]
  fn drag_above_minimum_follows_pointer() {
    let (ctx, mut app) = setup("t");
    let r = settle(&ctx, &mut app, 5);
    let r = drag_edge(&ctx, &mut app, r, 240.0);
    assert_width(r, 240.0);
    assert!(app.settings_open);
    assert_fits(r);
  }

  #[test]
  fn widest_values_fit_at_minimum() {
    let (ctx, mut app) = setup("t");
    widest(&mut app);
    let r = settle(&ctx, &mut app, 5);
    let r = drag_edge(&ctx, &mut app, r, SETTINGS_MIN);
    assert_width(r, SETTINGS_MIN);
    assert_fits(r);
  }

  #[test]
  fn fits_at_every_allowed_width() {
    let (ctx, mut app) = setup(LONG_NAME);
    widest(&mut app);
    let mut r = settle(&ctx, &mut app, 5);
    let mut width = SETTINGS_MIN;
    while width <= SETTINGS_MAX {
      r = drag_edge(&ctx, &mut app, r, width);
      assert_width(r, width);
      assert!(app.settings_open);
      assert_fits(r);
      width += 10.0;
    }
  }

  #[test]
  fn panel_fits_in_every_kind_with_a_long_series_name() {
    let kinds = [
      (PlotType::Both, Kind::Xy),
      (PlotType::Hist, Kind::Hist),
      (PlotType::Points3d, Kind::ThreeD),
    ];
    for (plot_type, kind) in kinds {
      let (ctx, mut app) = app_with(|st| {
        for i in 0..20 {
          let t = i as f64;
          st.push_point(LONG_NAME, None, t.sin(), Some(t.cos()))
            .unwrap();
          st.push_point("short", None, t, Some(-t)).unwrap();
        }
        // The widest geometry label.
        st.geoms.insert(LONG_NAME.to_string(), Geom::Points);
        st.set_type(plot_type, None).unwrap();
      });
      assert_eq!(lock(&app.state).kind, kind);
      widest(&mut app);
      let r = settle(&ctx, &mut app, 5);
      let r = drag_edge(&ctx, &mut app, r, SETTINGS_MIN);
      assert_width(r, SETTINGS_MIN);
      assert_fits(r);
    }
  }

  #[test]
  fn hide_and_show_buttons() {
    let (ctx, mut app) = setup("t");
    let shown = settle(&ctx, &mut app, 5);
    click(&ctx, &mut app, shown.button.center());
    let hidden = settle(&ctx, &mut app, 30);
    assert!(!app.settings_open);
    assert!(
      hidden.outer.width() < 40.0,
      "hidden panel is {} wide",
      hidden.outer.width()
    );
    assert_fits(hidden);

    click(&ctx, &mut app, hidden.button.center());
    let back = settle(&ctx, &mut app, 30);
    assert!(app.settings_open);
    assert_width(back, SETTINGS_DEFAULT);
    assert_fits(back);
  }

  #[test]
  fn clicking_histogram_sets_the_kind() {
    let (ctx, mut app) = setup("t");
    let out = settled_output(&ctx, &mut app);
    let version = lock(&app.state).version;
    click(&ctx, &mut app, text_at(&out, "Histogram"));
    let st = lock(&app.state);
    assert_eq!(st.kind, Kind::Hist);
    assert!(st.version > version, "a kind change bumps the version");
  }

  #[test]
  fn clicking_3d_sets_the_kind_when_every_series_has_z() {
    // A control for the test above: the same click works once every series has z.
    let (ctx, mut app) = app_with(|st| {
      st.push_point("a", None, 1.0, Some(2.0)).unwrap();
      st.push_point("b", None, 2.0, Some(3.0)).unwrap();
    });
    let out = settled_output(&ctx, &mut app);
    click(&ctx, &mut app, text_at(&out, "3D"));
    assert_eq!(lock(&app.state).kind, Kind::ThreeD);
  }

  #[test]
  fn clicking_3d_leaves_the_kind_unchanged_while_a_series_lacks_z() {
    // `setup` has a series without z.
    let (ctx, mut app) = setup("t");
    let out = settled_output(&ctx, &mut app);
    click(&ctx, &mut app, text_at(&out, "3D"));
    assert_eq!(lock(&app.state).kind, Kind::Xy);
  }

  #[test]
  fn all_series_lines_sets_the_default_and_clears_the_series_geometries() {
    let (ctx, mut app) = setup("t");
    lock(&app.state)
      .geoms
      .insert("sine".to_string(), Geom::Points);
    let version = lock(&app.state).version;
    let out = settled_output(&ctx, &mut app);
    click(&ctx, &mut app, text_at(&out, "Lines"));
    let st = lock(&app.state);
    assert_eq!(st.default_geom, Geom::Lines);
    assert!(
      st.geoms.is_empty(),
      "series geometries left: {:?}",
      st.geoms
    );
    assert!(st.version > version);
  }

  #[test]
  fn xy_frames_draw_each_series_with_its_own_geometry() {
    let (ctx, mut app) = app_with(|st| {
      // Long and sorted, so that its line is decimated by M4; long and unsorted, so that its
      // line is decimated in data order.
      for i in 0..6000 {
        let t = i as f64;
        st.push_point("sorted", None, (t * 0.01).sin(), None)
          .unwrap();
        st.push_point("unsorted", Some(-t), t.cos(), None).unwrap();
      }
      for i in 0..200 {
        st.push_point("few", None, i as f64, None).unwrap();
      }
      st.geoms.insert("sorted".to_string(), Geom::Lines);
      st.geoms.insert("few".to_string(), Geom::Points);
    });
    for _ in 0..3 {
      whole_frame(&ctx, &mut app, Vec::new());
    }
    assert!(app.decimated.is_some(), "the long series are decimated");
  }

  #[test]
  fn empty_plot_draws_in_every_kind() {
    for plot_type in [PlotType::Both, PlotType::Hist, PlotType::Points3d] {
      let (ctx, mut app) = app_with(|st| st.set_type(plot_type, None).unwrap());
      for _ in 0..3 {
        whole_frame(&ctx, &mut app, Vec::new());
      }
    }
  }

  #[test]
  fn histogram_frames_in_both_layouts_cache_the_bins() {
    let (ctx, mut app) = app_with(|st| {
      for i in 0..50 {
        st.push_point("a", None, i as f64, None).unwrap();
        st.push_point("b", None, 2.0 * i as f64, None).unwrap();
      }
      st.set_type(PlotType::Hist, None).unwrap();
    });
    for layout in [HistLayout::Side, HistLayout::Stack] {
      app.hist_layout = layout;
      let mut out = whole_frame_in(&ctx, &mut app, Vec::new(), TALL);
      for _ in 0..2 {
        out = whole_frame_in(&ctx, &mut app, Vec::new(), TALL);
      }
      // 100 values: Sturges gives 8 bins, which the status line and the group both show.
      let cache = app.hist_cache.as_ref().expect("the histogram is cached");
      assert_eq!(cache.hist.as_ref().map(Histogram::bins), Some(8));
      assert_eq!(cache.key, (lock(&app.state).version, BinRule::Sturges, 2));
      assert!(
        texts(&out).iter().any(|(t, _)| t.ends_with("· 8 bins")),
        "the status line does not show 8 bins"
      );
    }
  }

  #[test]
  fn three_d_frames_report_the_drawn_counts() {
    let (ctx, mut app) = app_with(|st| {
      for (x, y, z) in lorenz(5000) {
        st.push_point("lorenz", Some(x), y, Some(z)).unwrap();
      }
      for i in 0..20_000 {
        let t = i as f64;
        st.push_point(
          "cloud",
          Some((t * 0.618_034).fract()),
          (t * 0.381_966).fract(),
          Some((t * 0.569_840).fract()),
        )
        .unwrap();
      }
      st.set_type(PlotType::Lines3d, Some("lorenz")).unwrap();
      st.set_type(PlotType::Points3d, Some("cloud")).unwrap();
    });
    for _ in 0..3 {
      whole_frame(&ctx, &mut app, Vec::new());
    }
    let (marks, total) = app.decimated.expect("the cloud is decimated");
    assert_eq!(total, 25_000);
    assert!(marks < total, "{marks} marks for {total} points");
  }

  #[test]
  fn side_bars_lie_inside_their_bin_and_do_not_overlap() {
    let counts = vec![vec![3, 0, 5, 1], vec![2, 4, 0, 1], vec![0, 0, 7, 9]];
    let h = Histogram {
      start: -2.0,
      width: 0.5,
      counts: counts.clone(),
    };
    let mut bins: Vec<Vec<(f64, f64)>> = vec![Vec::new(); h.bins()];
    for (g, group) in counts.iter().enumerate() {
      let bars = bar_layout(
        &h,
        &h.heights(Height::Count, false),
        HistLayout::Side,
        g,
        counts.len(),
      );
      assert_eq!(bars.len(), h.bins());
      for (b, &(arg, width, height)) in bars.iter().enumerate() {
        assert_eq!(height, group[b] as f64, "height of group {g} in bin {b}");
        assert!((width - 0.9 * h.width / counts.len() as f64).abs() < EPS);
        let lo = h.start + b as f64 * h.width;
        let hi = lo + h.width;
        let (left, right) = (arg - width / 2.0, arg + width / 2.0);
        assert!(
          left >= lo - EPS && right <= hi + EPS,
          "group {g} in bin {b} spans {left}..{right}, outside {lo}..{hi}"
        );
        bins[b].push((left, right));
      }
    }
    for bar_edges in &bins {
      for (i, a) in bar_edges.iter().enumerate() {
        for b in &bar_edges[i + 1..] {
          assert!(
            a.1 <= b.0 + EPS || b.1 <= a.0 + EPS,
            "bars {a:?} and {b:?} overlap"
          );
        }
      }
    }
  }

  #[test]
  fn stacked_bars_are_centred_with_the_counts_as_heights() {
    let counts = vec![vec![3, 0, 5], vec![2, 4, 0]];
    let h = Histogram {
      start: 1.0,
      width: 2.0,
      counts: counts.clone(),
    };
    for (g, group) in counts.iter().enumerate() {
      let bars = bar_layout(
        &h,
        &h.heights(Height::Count, true),
        HistLayout::Stack,
        g,
        counts.len(),
      );
      assert_eq!(bars.len(), h.bins());
      for (b, &(arg, width, height)) in bars.iter().enumerate() {
        assert!(
          (arg - h.center(b)).abs() < EPS,
          "bar {g} of bin {b} is off centre"
        );
        assert!((width - 0.9 * h.width).abs() < EPS);
        assert_eq!(height, group[b] as f64);
      }
    }
  }

  #[test]
  fn log_series_drops_points_without_a_log_place() {
    let mut st = PlotState::new();
    // Not sorted in x: the zero comes after the 1.
    for (x, y) in [
      (1.0, 10.0),
      (0.0, 5.0),
      (10.0, -1.0),
      (100.0, 1000.0),
      (1000.0, 0.5),
    ] {
      st.push_point("a", Some(x), y, None).unwrap();
    }
    // Sorted in x, with the same values but no zero.
    for (x, y) in [(1.0, 10.0), (10.0, -1.0), (100.0, 100.0), (1000.0, 0.5)] {
      st.push_point("b", Some(x), y, None).unwrap();
    }
    let (mapped, starts, dropped) = log_series(&st.series, [true, true]);
    assert_eq!(dropped, 3);
    assert_eq!(mapped[0].sorted, st.series[0].sorted);
    assert_eq!(mapped[1].sorted, st.series[1].sorted);
    let points = |s: &Series| s.points.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>();
    let close = |got: &[(f64, f64)], want: &[(f64, f64)]| {
      got.len() == want.len()
        && got
          .iter()
          .zip(want)
          .all(|(g, w)| (g.0 - w.0).abs() < EPS && (g.1 - w.1).abs() < EPS)
    };
    let a = points(&mapped[0]);
    assert!(
      close(&a, &[(0.0, 1.0), (2.0, 3.0), (3.0, 0.5f64.log10())]),
      "{a:?}"
    );
    let b = points(&mapped[1]);
    assert!(
      close(&b, &[(0.0, 1.0), (2.0, 2.0), (3.0, 0.5f64.log10())]),
      "{b:?}"
    );
    assert!(
      b.windows(2).all(|w| w[0].0 <= w[1].0),
      "{b:?} is not sorted"
    );
    // In b the second point was left out, so a new run starts at the second mapped point.
    assert_eq!(starts[1], vec![1]);
  }

  #[test]
  fn runs_split_at_the_starts() {
    let pts: Vec<PlotPoint> = (0..6).map(|i| PlotPoint::new(i as f64, 1.0)).collect();
    let lens = |starts: &[usize]| {
      runs(&pts, starts)
        .map(<[PlotPoint]>::len)
        .collect::<Vec<_>>()
    };
    assert_eq!(lens(&[]), [6]);
    assert_eq!(lens(&[2, 5]), [2, 3, 1]);
    // Out-of-range or leading starts don't make empty runs.
    assert_eq!(lens(&[0, 6, 9]), [6]);
    // Leading and trailing gaps make no run start: [_, a, b, _, c] keeps [a, b] and [c].
    let mut st = PlotState::new();
    for (x, y) in [
      (1.0, -1.0),
      (2.0, 1.0),
      (3.0, 2.0),
      (4.0, 0.0),
      (5.0, 3.0),
      (6.0, -2.0),
    ] {
      st.push_point("s", Some(x), y, None).unwrap();
    }
    let (mapped, starts, dropped) = log_series(&st.series, [false, true]);
    assert_eq!((dropped, starts[0].clone()), (3, vec![2]));
    let lens: Vec<usize> = runs(mapped[0].points.as_slices().0, &starts[0])
      .map(<[PlotPoint]>::len)
      .collect();
    assert_eq!(lens, [2, 1]);
  }

  #[test]
  fn mapped_series_is_reused_until_the_data_or_the_axes_change() {
    let mut st = PlotState::new();
    st.push_point("a", Some(1.0), 1.0, None).unwrap();
    st.push_point("a", Some(0.0), 1.0, None).unwrap();
    let mut cache = None;
    let (_, _, dropped) = mapped_series(&mut cache, &st, [true, false]);
    assert_eq!(dropped, 1);
    // Marks the cache. Nothing has changed, so the next call must return it as it is.
    cache.as_mut().expect("the cache is kept").dropped = 99;
    let (_, _, dropped) = mapped_series(&mut cache, &st, [true, false]);
    assert_eq!(dropped, 99, "rebuilt although nothing changed");
    // A new point changes the version, so the cache is rebuilt.
    st.push_point("a", Some(4.0), 1.0, None).unwrap();
    let (series, _, dropped) = mapped_series(&mut cache, &st, [true, false]);
    assert_eq!(dropped, 1);
    assert_eq!(series[0].points.len(), 2);
    // Other log axes: rebuilt too.
    cache.as_mut().expect("the cache is kept").dropped = 99;
    let (_, _, dropped) = mapped_series(&mut cache, &st, [true, true]);
    assert_eq!(dropped, 1);
    // No log axis: the series as they are, and the cache is released.
    let (series, _, dropped) = mapped_series(&mut cache, &st, [false, false]);
    assert_eq!((dropped, series[0].points.len()), (0, 3));
    assert!(cache.is_none());
  }

  #[test]
  fn log_grid_draws_decades_stronger_than_subdivisions() {
    let grid = |lo: f64, hi: f64| {
      log_grid(GridInput {
        bounds: (lo, hi),
        base_step_size: 1.0,
      })
    };
    // About three decades: whole decades only, all with the strong step.
    let wide = grid(-0.3, 3.2);
    let values: Vec<f64> = wide.iter().map(|m| m.value).collect();
    assert_eq!(values, [0.0, 1.0, 2.0, 3.0]);
    assert!(wide.iter().all(|m| m.step_size == 1.0));
    // 1 to 100: 1, 2, 5, 10, 20 and 50, of which 1 and 10 are decades.
    let narrow = grid(0.0, 1.99);
    assert_eq!(narrow.len(), 6);
    let decades: Vec<f64> = narrow
      .iter()
      .filter(|m| m.step_size == 1.0)
      .map(|m| m.value)
      .collect();
    assert_eq!(decades, [0.0, 1.0]);
    assert_eq!(narrow.iter().filter(|m| m.step_size < 1.0).count(), 4);
  }

  #[test]
  fn log_bars_stack_on_cumulative_counts() {
    // Group 0 is empty in bin 0 and group 1 in bin 1. Bin 2 holds 4 values in each group.
    let h = Histogram {
      start: 0.0,
      width: 1.0,
      counts: vec![vec![0, 1, 4, 0], vec![5, 0, 4, 3]],
    };
    // Group 0 rises from zero to log 1 in bin 1 and to log 4 in bin 2. Bin 0 is left out.
    assert_bars(
      &log_bars(&h, &h.heights(Height::Count, true), HistLayout::Stack, 0, 2),
      &[(1.5, 0.9, 0.0, 0.0), (2.5, 0.9, 0.0, 4f64.log10())],
    );
    // Group 1 rises from zero to log 5 in bin 0. In bin 2 it sits on log 4 and reaches log 8,
    // and in bin 3 it rises from zero to log 3. Bin 1 is left out.
    assert_bars(
      &log_bars(&h, &h.heights(Height::Count, true), HistLayout::Stack, 1, 2),
      &[
        (0.5, 0.9, 0.0, 5f64.log10()),
        (2.5, 0.9, 4f64.log10(), 2f64.log10()),
        (3.5, 0.9, 0.0, 3f64.log10()),
      ],
    );
  }

  #[test]
  fn log_bars_side_rise_to_the_log_of_each_count() {
    let h = Histogram {
      start: 0.0,
      width: 1.0,
      counts: vec![vec![0, 1, 10], vec![3, 0, 100]],
    };
    // Two groups: bars 0.45 wide, the first at 0.05 + 0.5 * 0.45 into the bin, the second at
    // 0.05 + 1.5 * 0.45.
    assert_bars(
      &log_bars(&h, &h.heights(Height::Count, false), HistLayout::Side, 0, 2),
      &[(1.275, 0.45, 0.0, 0.0), (2.275, 0.45, 0.0, 1.0)],
    );
    assert_bars(
      &log_bars(&h, &h.heights(Height::Count, false), HistLayout::Side, 1, 2),
      &[(0.725, 0.45, 0.0, 3f64.log10()), (2.725, 0.45, 0.0, 2.0)],
    );
  }

  #[test]
  fn log_bars_of_densities_rise_from_the_decade_below_the_smallest() {
    // Four values in bins of width 1: densities 0.25 and 0.75, so the floor is log 0.1 = -1.
    let h = Histogram {
      start: 0.0,
      width: 1.0,
      counts: vec![vec![1, 0, 3]],
    };
    assert_bars(
      &log_bars(
        &h,
        &h.heights(Height::Density, false),
        HistLayout::Side,
        0,
        1,
      ),
      &[
        (0.5, 0.9, -1.0, 0.25f64.log10() + 1.0),
        (2.5, 0.9, -1.0, 0.75f64.log10() + 1.0),
      ],
    );
  }

  #[test]
  fn log_frames_run_in_every_kind() {
    for plot_type in [PlotType::Both, PlotType::Hist, PlotType::Points3d] {
      let (ctx, mut app) = app_with(|st| {
        for i in 0..40 {
          let t = i as f64;
          // Values <= 0 on every axis; z is there for the 3D plot.
          st.push_point("a", Some(t - 5.0), t - 3.0, Some(t - 7.0))
            .unwrap();
        }
        st.set_type(plot_type, None).unwrap();
      });
      app.log = [true; 3];
      for _ in 0..3 {
        whole_frame(&ctx, &mut app, Vec::new());
      }
    }
  }

  #[test]
  fn log_frames_count_the_points_left_out_in_the_status() {
    // Runs a few frames, so that the status shows the points left out by the last one. The
    // frames are tall enough for the status line to be drawn.
    let run = |ctx: &egui::Context, app: &mut PlotApp| {
      let mut out = whole_frame_in(ctx, app, Vec::new(), TALL);
      for _ in 0..2 {
        out = whole_frame_in(ctx, app, Vec::new(), TALL);
      }
      out
    };
    let shows =
      |out: &egui::FullOutput, text: &str| texts(out).iter().any(|(t, _)| t.ends_with(text));

    // x–y: (10, 0) has no log y and (-5, 100) no log x, so two points are left out.
    let (ctx, mut app) = app_with(|st| {
      for (x, y) in [
        (1.0, 1.0),
        (10.0, 0.0),
        (100.0, 10.0),
        (-5.0, 100.0),
        (1000.0, 1000.0),
      ] {
        st.push_point("a", Some(x), y, None).unwrap();
      }
    });
    app.log = [true, true, false];
    let out = run(&ctx, &mut app);
    assert!(shows(&out, "· 2 ≤ 0 hidden"), "{:?}", texts(&out));
    app.log = [false; 3];
    let out = run(&ctx, &mut app);
    assert!(!shows(&out, "hidden"), "{:?}", texts(&out));

    // Histogram: the values are y, so log x leaves out the 0 and the -2, while log counts
    // leave out nothing.
    let (ctx, mut app) = app_with(|st| {
      for y in [1.0, 0.0, 5.0, -2.0, 3.0, 4.0] {
        st.push_point("a", None, y, None).unwrap();
      }
      st.set_type(PlotType::Hist, None).unwrap();
    });
    app.log = [true, false, false];
    let out = run(&ctx, &mut app);
    assert!(shows(&out, "· 2 ≤ 0 hidden"), "{:?}", texts(&out));
    app.log = [false, true, false];
    let out = run(&ctx, &mut app);
    assert!(!shows(&out, "hidden"), "{:?}", texts(&out));
  }

  #[test]
  fn sig4_keeps_four_significant_digits() {
    let cases = [
      (1234.5678, "1235"),
      (0.00123456, "0.001235"),
      (12.5, "12.5"),
      (1.0, "1"),
      (-2.5, "-2.5"),
      (123456.0, "1.235e5"),
      (1e7, "1e7"),
      (0.00001234, "1.234e-5"),
      (0.0, "0"),
    ];
    for (v, text) in cases {
      assert_eq!(sig4(v), text);
    }
  }

  #[test]
  fn hover_shows_the_values_before_the_log() {
    let at = |x: f64, y: f64| HoverPosition::NearDataPoint {
      plot_name: "a",
      position: PlotPoint::new(x, y),
      index: 0,
    };
    assert_eq!(
      hover_text(&at(2.0, -1.0), [true, true]),
      "a\nx = 100\ny = 0.1"
    );
    assert_eq!(
      hover_text(&at(2.5, 1234.5678), [false, false]),
      "a\nx = 2.5\ny = 1235"
    );
  }

  #[test]
  fn axis_titles_mark_the_log_axes() {
    assert_eq!(axis_title("time", false), "time");
    assert_eq!(axis_title("time", true), "time (log)");
    assert_eq!(axis_title("", false), "");
    assert_eq!(axis_title("", true), "(log)");
  }

  #[test]
  fn the_app_icon_decodes() {
    let icon = app_icon();
    assert_eq!((icon.width, icon.height), (256, 256));
    assert_eq!(icon.rgba.len(), 256 * 256 * 4);
  }

  #[test]
  fn glyphs_are_in_default_fonts() {
    let (ctx, _) = setup("t");
    // Fonts are loaded by the first frame.
    let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
    output.textures_delta.clear();
    let font = egui::FontId::proportional(14.0);
    for glyph in [HIDE_GLYPH, SHOW_GLYPH, "⏶", "⏷", "⌘", "·", "–", "…"] {
      assert!(
        ctx.fonts_mut(|f| f.has_glyphs(&font, glyph)),
        "no glyph for {glyph}"
      );
    }
  }

  #[test]
  fn copy_menu_offers_the_point_and_the_cursor_when_snapped() {
    let (ctx, mut app) = snapped_app();
    let at = plot_transform(&ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(0.1, 0.987));
    let released = click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    assert!(copied(&released).is_empty(), "a right click copies nothing");
    let out = whole_settled(&ctx, &mut app, 2);
    assert_eq!(
      texts_starting(&out, "Copy point"),
      ["Copy point  a: 0.1, 0.987"]
    );
    assert_eq!(texts_starting(&out, "Copy cursor").len(), 1);
    // The pointer is still over the plot, but the menu replaces the hover label.
    assert!(!texts(&out).iter().any(|(t, _)| t.contains("x = ")));

    let out = click_in(
      &ctx,
      &mut app,
      text_starting_at(&out, "Copy point"),
      egui::PointerButton::Primary,
    );
    assert_eq!(copied(&out), ["0.1,0.987"]);
    let out = whole_settled(&ctx, &mut app, 2);
    assert!(
      texts_starting(&out, "Copy point").is_empty()
        && texts_starting(&out, "Copy cursor").is_empty(),
      "the menu closes after a copy"
    );
  }

  #[test]
  fn copy_menu_copies_the_cursor_away_from_data() {
    let (ctx, mut app) = app_with(|st| {
      for (x, y) in [(0.0, 0.0), (1.0, 1.0)] {
        st.push_point("a", Some(x), y, None).unwrap();
      }
    });
    whole_settled(&ctx, &mut app, 3);
    let plot = plot_transform(&ctx, XY_PLOT_ID);
    // Well off the segment from (0, 0) to (1, 1), which the hover snaps to along its length.
    let at = plot.position_from_point(&PlotPoint::new(0.5, 0.2));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let out = whole_settled(&ctx, &mut app, 2);
    assert!(texts_starting(&out, "Copy point").is_empty());
    assert_eq!(texts_starting(&out, "Copy cursor").len(), 1);

    let out = click_in(
      &ctx,
      &mut app,
      text_starting_at(&out, "Copy cursor"),
      egui::PointerButton::Primary,
    );
    let text = copied(&out);
    assert_eq!(text.len(), 1, "one copy: {text:?}");
    let (x, y) = parse_pair(&text[0]);
    let bounds = plot.bounds();
    let [min, max] = [bounds.min(), bounds.max()];
    assert!(
      (min[0]..=max[0]).contains(&x) && (min[1]..=max[1]).contains(&y),
      "{x},{y} is outside the plot {min:?}..{max:?}"
    );
    assert!(
      (x - 0.5).abs() < 0.01 && (y - 0.2).abs() < 0.01,
      "{x},{y} is not the cursor"
    );
  }

  #[test]
  fn copy_menu_copies_the_original_values_on_a_log_axis() {
    let (ctx, mut app) = app_with(|st| {
      for (x, y) in [(0.1, 1000.0), (0.5, 10.0), (1.0, 0.1)] {
        st.push_point("a", Some(x), y, None).unwrap();
      }
    });
    app.log = [false, true, false];
    whole_settled(&ctx, &mut app, 3);
    // On the log axis the point 1000 lies at log10(1000) = 3.
    let at = plot_transform(&ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(0.1, 3.0));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let out = whole_settled(&ctx, &mut app, 2);
    assert_eq!(
      texts_starting(&out, "Copy point"),
      ["Copy point  a: 0.1, 1000"]
    );

    let out = click_in(
      &ctx,
      &mut app,
      text_starting_at(&out, "Copy point"),
      egui::PointerButton::Primary,
    );
    assert_eq!(copied(&out), ["0.1,1000"]);
  }

  #[test]
  fn histogram_copy_menu_offers_only_the_cursor() {
    let (ctx, mut app) = app_with(|st| {
      for i in 0..50 {
        st.push_point("a", None, i as f64, None).unwrap();
      }
      st.set_type(PlotType::Hist, None).unwrap();
    });
    whole_settled(&ctx, &mut app, 3);
    let at = plot_transform(&ctx, HIST_PLOT_ID).frame().center();
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let out = whole_settled(&ctx, &mut app, 2);
    assert!(texts_starting(&out, "Copy point").is_empty());
    assert_eq!(texts_starting(&out, "Copy cursor").len(), 1);
    // Cursors are placed from the x–y plot only.
    assert!(texts_starting(&out, "Cursor C").is_empty());

    let out = click_in(
      &ctx,
      &mut app,
      text_starting_at(&out, "Copy cursor"),
      egui::PointerButton::Primary,
    );
    let text = copied(&out);
    assert_eq!(text.len(), 1, "one copy: {text:?}");
    parse_pair(&text[0]);
  }

  #[test]
  fn three_d_right_click_opens_no_menu() {
    let (ctx, mut app) = app_with(|st| {
      for i in 0..20 {
        let t = i as f64;
        st.push_point("a", Some(t), t.sin(), Some(t.cos())).unwrap();
      }
      st.set_type(PlotType::Points3d, None).unwrap();
    });
    whole_settled(&ctx, &mut app, 3);
    let released = click_in(
      &ctx,
      &mut app,
      egui::pos2(555.0, 280.0),
      egui::PointerButton::Secondary,
    );
    let out = whole_settled(&ctx, &mut app, 2);
    assert!(copied(&released).is_empty());
    assert!(
      texts_starting(&out, "Copy point").is_empty()
        && texts_starting(&out, "Copy cursor").is_empty(),
      "{:?}",
      texts(&out)
    );
  }

  #[test]
  fn right_drag_box_zooms_and_opens_no_menu() {
    let (ctx, mut app) = snapped_app();
    let plot = plot_transform(&ctx, XY_PLOT_ID);
    let start = plot.position_from_point(&PlotPoint::new(0.2, 0.2));
    let end = plot.position_from_point(&PlotPoint::new(0.6, 0.6));
    let before = plot.bounds().width();

    whole_frame(&ctx, &mut app, vec![pointer_moved(start)]);
    whole_frame(
      &ctx,
      &mut app,
      vec![
        pointer_moved(start),
        button_event(egui::PointerButton::Secondary, start, true),
      ],
    );
    const STEPS: usize = 10;
    for i in 1..=STEPS {
      let pos = start + (end - start) * (i as f32 / STEPS as f32);
      whole_frame(&ctx, &mut app, vec![pointer_moved(pos)]);
    }
    let released = whole_frame(
      &ctx,
      &mut app,
      vec![button_event(egui::PointerButton::Secondary, end, false)],
    );
    let out = whole_settled(&ctx, &mut app, 2);

    assert!(copied(&released).is_empty());
    assert!(
      texts_starting(&out, "Copy point").is_empty()
        && texts_starting(&out, "Copy cursor").is_empty(),
      "a drag opens no menu"
    );
    assert!(!app.follow, "the box zoom turns follow off");
    let zoomed = plot_transform(&ctx, XY_PLOT_ID).bounds().width();
    assert!(
      zoomed < 0.9 * before,
      "width {zoomed} is not zoomed in on {before}"
    );
  }

  #[test]
  fn copy_menu_keeps_the_values_of_its_click() {
    let (ctx, mut app) = snapped_app();
    let plot = plot_transform(&ctx, XY_PLOT_ID);
    let at = plot.position_from_point(&PlotPoint::new(0.1, 0.987));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let open = whole_settled(&ctx, &mut app, 2);
    let cursor = texts_starting(&open, "Copy cursor");
    assert_eq!(cursor.len(), 1);

    // Moved away, over the plot where no data lies: the hover snaps elsewhere, the menu does not.
    let away = plot.position_from_point(&PlotPoint::new(0.9, 0.1));
    whole_frame(&ctx, &mut app, vec![pointer_moved(away)]);
    let moved = whole_settled(&ctx, &mut app, 3);
    assert_eq!(texts_starting(&moved, "Copy cursor"), cursor);
    assert_eq!(
      texts_starting(&moved, "Copy point"),
      ["Copy point  a: 0.1, 0.987"]
    );

    let out = click_in(
      &ctx,
      &mut app,
      text_starting_at(&moved, "Copy point"),
      egui::PointerButton::Primary,
    );
    assert_eq!(copied(&out), ["0.1,0.987"]);
  }

  #[test]
  fn copy_note_shows_for_1_2_seconds() {
    let (ctx, mut app) = snapped_app();
    let at = plot_transform(&ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(0.1, 0.987));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let open = whole_settled(&ctx, &mut app, 2);
    let released = click_in(
      &ctx,
      &mut app,
      text_starting_at(&open, "Copy point"),
      egui::PointerButton::Primary,
    );
    assert_eq!(copied(&released), ["0.1,0.987"]);
    let shows = |out: &egui::FullOutput| texts(out).iter().any(|(t, _)| t == "Copied 0.1,0.987");
    // The note's area is laid out invisibly on its first frame, so it shows from the next one.
    assert!(shows(&whole_settled(&ctx, &mut app, 1)));
    // Half a second on, the note is still there; 1.5 s on, it is gone.
    assert!(shows(&whole_settled(&ctx, &mut app, 30)));
    assert!(
      !shows(&whole_settled(&ctx, &mut app, 60)),
      "the note outlives 1.2 s"
    );
  }

  #[test]
  fn copy_menu_copies_the_pushed_values_on_every_axis_scale() {
    // 10^log10(12.5) is 12.500000000000002, so copying through the log axis would be wrong.
    let samples = [
      ((12.5, 3.7), "12.5,3.7"),
      ((3.7, 0.3), "3.7,0.3"),
      ((0.3, 12.5), "0.3,12.5"),
    ];
    let drawn = |v: f64, log: bool| {
      if log {
        to_log(v).expect("a positive value")
      } else {
        v
      }
    };
    for logs in [[false, false], [true, false], [false, true], [true, true]] {
      let (ctx, mut app) = app_with(|st| {
        for ((x, y), _) in samples {
          st.push_point("a", Some(x), y, None).unwrap();
        }
      });
      app.log = [logs[0], logs[1], false];
      whole_settled(&ctx, &mut app, 3);
      for ((x, y), text) in samples {
        let plot = plot_transform(&ctx, XY_PLOT_ID);
        let at = plot.position_from_point(&PlotPoint::new(drawn(x, logs[0]), drawn(y, logs[1])));
        click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
        let open = whole_settled(&ctx, &mut app, 2);
        assert_eq!(
          texts_starting(&open, "Copy point").len(),
          1,
          "no point snapped at {text} on {logs:?}"
        );
        let out = click_in(
          &ctx,
          &mut app,
          text_starting_at(&open, "Copy point"),
          egui::PointerButton::Primary,
        );
        assert_eq!(copied(&out), [text], "on {logs:?}");
      }
    }
  }

  #[test]
  fn copy_menu_finds_the_sample_of_a_decimated_log_series() {
    // Longer than LOD_MIN and sorted, so its line and its points are decimated to fit the screen.
    let samples: Vec<(f64, f64)> = (0..6000)
      .map(|i| (1.0 + i as f64 * 0.37, 0.3 + i as f64 * 0.11))
      .collect();
    let (ctx, mut app) = app_with(|st| {
      for &(x, y) in &samples {
        st.push_point("a", Some(x), y, None).unwrap();
      }
    });
    app.log = [true, true, false];
    whole_settled(&ctx, &mut app, 3);
    let (x, y) = samples[3001];
    let plot = plot_transform(&ctx, XY_PLOT_ID);
    let at = plot.position_from_point(&PlotPoint::new(
      to_log(x).expect("positive"),
      to_log(y).expect("positive"),
    ));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let open = whole_settled(&ctx, &mut app, 2);
    assert_eq!(texts_starting(&open, "Copy point").len(), 1);
    let out = click_in(
      &ctx,
      &mut app,
      text_starting_at(&open, "Copy point"),
      egui::PointerButton::Primary,
    );
    // The point snapped to is a kept sample, which must be copied as pushed. Many of these
    // values come back inexact through log10, so a copy through 10^v would not match any sample.
    let text = copied(&out);
    assert_eq!(text.len(), 1, "one copy: {text:?}");
    assert!(
      samples.iter().any(|(x, y)| format!("{x},{y}") == text[0]),
      "{} is not a sample",
      text[0]
    );
  }

  /// The copy menu open over a snapped point, rendered at 2 pixels per point for a look. Writes
  /// `copy-menu.png` into the directory named by `COMPLOT_SNAPSHOT_DIR`, if it is set.
  #[test]
  #[ignore = "writes PNG files: set COMPLOT_SNAPSHOT_DIR and run with --ignored"]
  fn copy_menu_snapshot() {
    let Some(dir) = std::env::var_os("COMPLOT_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
      return;
    };
    let (ctx, mut app) = app_with(|st| {
      for i in 0..300 {
        let t = i as f64 * 0.05;
        st.push_point("sine", Some(t), t.sin(), None).unwrap();
        st.push_point("cosine", Some(t), t.cos(), None).unwrap();
      }
    });
    let mut renderer = crate::snapshot::Renderer::default();
    for _ in 0..3 {
      frame_at_2x(&ctx, &mut renderer, &mut app, Vec::new());
    }
    let t: f64 = 31.0 * 0.05;
    let at = plot_transform(&ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(t, t.sin()));
    let secondary = egui::PointerButton::Secondary;
    frame_at_2x(&ctx, &mut renderer, &mut app, vec![pointer_moved(at)]);
    frame_at_2x(
      &ctx,
      &mut renderer,
      &mut app,
      vec![pointer_moved(at), button_event(secondary, at, true)],
    );
    frame_at_2x(
      &ctx,
      &mut renderer,
      &mut app,
      vec![button_event(secondary, at, false)],
    );
    // The menu fades in over its first frames, so it is drawn fully only after some more.
    let mut last = None;
    for _ in 0..30 {
      last = Some(frame_at_2x(&ctx, &mut renderer, &mut app, Vec::new()));
    }
    renderer
      .render(&ctx, last.expect("frames ran"))
      .write_png(&dir.join("copy-menu.png"))
      .expect("the PNG is written");
  }

  #[test]
  #[ignore = "writes PNG files: set COMPLOT_SNAPSHOT_DIR and run with --ignored"]
  fn snapshots() {
    let Some(dir) = std::env::var_os("COMPLOT_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
      return;
    };
    let size = egui::vec2(900.0, 560.0);
    let shot = |file: &str, app: &mut PlotApp| {
      let image = crate::snapshot::snapshot(size, 2.0, 20, |ui| app.draw(ui));
      image
        .write_png(&dir.join(file))
        .expect("the PNG is written");
    };

    let (_, mut xy) = app_with(|st| {
      for i in 0..300 {
        let t = i as f64;
        st.push_point("sine", None, (t * 0.05).sin(), None).unwrap();
        st.push_point("cosine", None, (t * 0.05).cos(), None)
          .unwrap();
      }
    });
    shot("xy.png", &mut xy);

    let hist_data = |st: &mut PlotState| {
      for i in 0..400 {
        let t = i as f64;
        st.push_point("a", None, 3.0 * (t * 0.37).sin() + 1.0, None)
          .unwrap();
        st.push_point("b", None, 2.0 * (t * 0.23).cos() + 4.0, None)
          .unwrap();
        st.push_point("c", None, (t * 0.11).sin() + 2.0, None)
          .unwrap();
      }
      st.set_type(PlotType::Hist, None).unwrap();
    };
    let (_, mut hist_side) = app_with(hist_data);
    shot("hist_side.png", &mut hist_side);
    let (_, mut hist_stack) = app_with(hist_data);
    hist_stack.hist_layout = HistLayout::Stack;
    shot("hist_stack.png", &mut hist_stack);

    let (_, mut three_d) = app_with(|st| {
      for (x, y, z) in lorenz(5000) {
        st.push_point("lorenz", Some(x), y, Some(z)).unwrap();
      }
      for i in 0..20_000 {
        let t = i as f64;
        st.push_point(
          "cloud",
          Some((t * 0.618_034).fract()),
          (t * 0.381_966).fract(),
          Some((t * 0.569_840).fract()),
        )
        .unwrap();
      }
      st.set_type(PlotType::Lines3d, Some("lorenz")).unwrap();
      st.set_type(PlotType::Points3d, Some("cloud")).unwrap();
    });
    shot("3d.png", &mut three_d);

    // Exponential growth on a log y axis. The wave has values <= 0, which are left out.
    let (_, mut xy_log) = app_with(|st| {
      for i in 0..300 {
        let t = i as f64;
        st.push_point("growth", None, 10.0 * 1.04f64.powf(t), None)
          .unwrap();
        st.push_point("decay", None, 1e4 * 0.97f64.powf(t), None)
          .unwrap();
        st.push_point("wave", None, (t * 0.05).sin(), None).unwrap();
      }
    });
    xy_log.log = [false, true, false];
    shot("xy_log.png", &mut xy_log);

    // Log-normal values in two groups, binned in log x and stacked with log counts. The normal
    // deviates come from two low-discrepancy sequences, so the picture is the same on every run.
    let normal = |i: usize, salt: f64| {
      let t = i as f64;
      let u1 = (t * 0.618_034 + salt).fract().max(1e-9);
      let u2 = (t * 0.414_214 + 2.0 * salt).fract();
      (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    };
    let (_, mut hist_log) = app_with(|st| {
      for i in 0..600 {
        st.push_point("low", None, (0.5 * normal(i, 0.1)).exp(), None)
          .unwrap();
        st.push_point("high", None, (1.2 + 0.4 * normal(i, 0.7)).exp(), None)
          .unwrap();
      }
      st.set_type(PlotType::Hist, None).unwrap();
    });
    hist_log.log = [true, true, false];
    hist_log.hist_layout = HistLayout::Stack;
    shot("hist_log.png", &mut hist_log);
  }

  #[test]
  fn mapping_strip_is_shown_only_for_csv_rows_without_client_aes() {
    let has = |out: &egui::FullOutput| texts(out).iter().any(|(t, _)| t == "Copy --aes");
    let (ctx, mut app) = setup("t");
    assert!(!has(&whole_settled(&ctx, &mut app, 2)));
    let (ctx, mut app) = csv_app(&["t,a,b", "0,1,2"]);
    assert!(has(&whole_settled(&ctx, &mut app, 2)));
    let (ctx, mut app) = csv_app(&["t,a,b", "0,1,2"]);
    lock(&app.state).set_aes(Aes::parse("x=t").unwrap());
    assert!(!has(&whole_settled(&ctx, &mut app, 2)));
  }

  #[test]
  fn choosing_a_colour_in_the_strip_regroups_the_series() {
    let (ctx, mut app) = csv_app(&["t,k,v", "0,1,10", "1,2,20", "2,1,11"]);
    let shown = whole_settled(&ctx, &mut app, 3);
    // The first "none" is the colour drop-down, which comes before z.
    click_in(
      &ctx,
      &mut app,
      text_at(&shown, "none"),
      egui::PointerButton::Primary,
    );
    let open = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_on_top_at(&open, "k"),
      egui::PointerButton::Primary,
    );
    let st = lock(&app.state);
    let names: Vec<&str> = st.series.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["1", "2"]);
    assert_eq!(st.series[0].points.len(), 2);
    assert_eq!(st.series[1].points.len(), 1);
  }

  #[test]
  fn the_y_checkboxes_toggle_columns_and_keep_the_popup_open() {
    let (ctx, mut app) = csv_app(&["t,k,v", "0,1,10", "1,2,20"]);
    let shown = whole_settled(&ctx, &mut app, 3);
    click_in(
      &ctx,
      &mut app,
      text_at(&shown, "k, v"),
      egui::PointerButton::Primary,
    );
    let open = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_on_top_at(&open, "v"),
      egui::PointerButton::Primary,
    );
    assert_eq!(lock(&app.state).mapping().unwrap().y, ["k"]);
    // The popup is still open: its checkbox for v is still on screen.
    let open = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_on_top_at(&open, "v"),
      egui::PointerButton::Primary,
    );
    assert_eq!(lock(&app.state).mapping().unwrap().y, ["k", "v"]);
  }

  /// Clicks the text `from` on the strip, then the item `to` of the popup it opens.
  fn pick(ctx: &egui::Context, app: &mut PlotApp, from: &str, to: &str) {
    let shown = whole_settled(ctx, app, 3);
    click_in(
      ctx,
      app,
      text_at(&shown, from),
      egui::PointerButton::Primary,
    );
    let open = whole_settled(ctx, app, 2);
    click_in(
      ctx,
      app,
      text_on_top_at(&open, to),
      egui::PointerButton::Primary,
    );
  }

  #[test]
  fn a_colour_missing_from_a_new_file_is_shown_and_can_be_removed() {
    let (ctx, mut app) = csv_app(&["u,p,q", "0,1,2"]);
    lock(&app.state).remap(Aes::parse("x=u y=p g=gone").unwrap());
    assert!(lock(&app.state).series.is_empty());
    pick(&ctx, &mut app, "gone", "none");
    let st = lock(&app.state);
    assert_eq!(st.aes.g, None);
    assert_eq!(st.total_points(), 1);
  }

  #[test]
  fn the_only_y_on_show_cannot_be_unchecked() {
    let (ctx, mut app) = csv_app(&["t,b,c", "0,1,2"]);
    lock(&app.state).remap(Aes::parse("x=t y=gone,b").unwrap());
    pick(&ctx, &mut app, "gone, b", "b");
    assert_eq!(lock(&app.state).aes.y, ["gone", "b"]);
  }

  #[test]
  fn copy_aes_puts_the_mapping_on_the_clipboard() {
    let (ctx, mut app) = csv_app(&["t,k,v", "0,1,10"]);
    let shown = whole_settled(&ctx, &mut app, 3);
    let released = click_in(
      &ctx,
      &mut app,
      text_at(&shown, "Copy --aes"),
      egui::PointerButton::Primary,
    );
    assert_eq!(copied(&released), [r#"--aes "x=t y=k,v""#]);
  }

  #[test]
  fn rows_that_fit_no_mapping_ask_for_other_columns() {
    let (ctx, mut app) = csv_app(&["t,sensor,temp", "0,s1,20"]);
    let out = whole_settled(&ctx, &mut app, 3);
    assert!(
      texts(&out)
        .iter()
        .any(|(t, _)| t == "no row fits this mapping: choose the columns above")
    );
  }

  /// The mapping strip at the usual and the minimum window size, rendered for a look. Writes
  /// `strip-wide.png` and `strip-small.png` into the directory named by `COMPLOT_SHOTS`, if set.
  #[test]
  #[ignore = "writes PNG files: set COMPLOT_SHOTS and run with --ignored"]
  fn mapping_strip_snapshot() {
    let Some(dir) = std::env::var_os("COMPLOT_SHOTS").map(std::path::PathBuf::from) else {
      return;
    };
    let rows: Vec<String> = std::iter::once("t,temp,pressure,humidity,flow,speed".to_string())
      .chain((0..200).map(|i| {
        let t = i as f64 * 0.05;
        format!(
          "{t},{},{},{},{},{}",
          t.sin(),
          2.0 + t.cos(),
          0.5 * t.sin() + 1.0,
          t * 0.1,
          3.0 * (t * 0.5).cos()
        )
      }))
      .collect();
    let (_, mut app) = app_with(|st| {
      let mut chunk = Chunk::new();
      for row in &rows {
        chunk.ingest(st, row).unwrap();
      }
    });
    for (file, size) in [
      ("strip-wide.png", egui::vec2(900.0, 560.0)),
      ("strip-small.png", egui::vec2(480.0, 320.0)),
    ] {
      let image = crate::snapshot::snapshot(size, 2.0, 20, |ui| app.draw(ui));
      image
        .write_png(&dir.join(file))
        .expect("the PNG is written");
    }
  }

  /// Points from `(x, y)` pairs.
  fn pts(xy: &[(f64, f64)]) -> Vec<PlotPoint> {
    xy.iter().map(|&(x, y)| PlotPoint::new(x, y)).collect()
  }

  #[test]
  fn value_at_interpolates_and_bounds() {
    let p = pts(&[(0.0, 0.0), (1.0, 10.0), (2.0, 20.0)]);
    assert_eq!(value_at(&p, 1.0), Some(10.0));
    assert_eq!(value_at(&p, 1.5), Some(15.0));
    assert_eq!(value_at(&p, 2.5), None);
    assert_eq!(value_at(&p, -0.5), None);
    assert_eq!(value_at(&[], 0.0), None);
  }

  #[test]
  fn crossing_finds_latest_edge_before_until() {
    let p = pts(&[(0.0, 0.0), (1.0, 2.0), (2.0, 0.0), (3.0, 2.0), (4.0, 0.0)]);
    assert_eq!(crossing(&p, 1.0, Edge::Rising, 4.0), Some(2.5));
    assert_eq!(crossing(&p, 1.0, Edge::Falling, 4.0), Some(3.5));
    assert_eq!(crossing(&p, 1.0, Edge::Either, 4.0), Some(3.5));
    assert_eq!(crossing(&p, 1.0, Edge::Rising, 2.9), Some(0.5));
    assert_eq!(crossing(&p, 5.0, Edge::Either, 4.0), None);
  }

  #[test]
  fn legend_rows_show_cursor_values_and_deltas() {
    let series = vec![Series {
      name: "a".to_string(),
      points: VecDeque::from(pts(&[(0.0, 0.0), (1.0, 10.0), (2.0, 20.0)])),
      sorted: true,
      ..Default::default()
    }];
    let both = Cursors {
      at: [Some([0.5, 0.0]), Some([1.5, 0.0])],
      ..Default::default()
    };
    let rows = legend_rows(&both, &series, [false, false]);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].text, "C1  x = 0.5");
    assert_eq!(rows[1].small, vec!["Δx 1  1/Δx 1"]);
    assert_eq!(rows[2].small, vec!["C1 5  C2 15", "Δy 10  m 10"]);
    assert_eq!(rows[2].id, Some(egui::Id::new("a")));

    let one = Cursors {
      at: [Some([0.5, 0.0]), None],
      ..Default::default()
    };
    let rows = legend_rows(&one, &series, [false, false]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].small, vec!["C1 5"]);
  }

  #[test]
  fn legend_rows_mark_unsorted_series_and_trigger() {
    let mut series = vec![Series {
      name: "a".to_string(),
      points: VecDeque::from(pts(&[(0.0, 0.0), (1.0, 10.0)])),
      sorted: false,
      ..Default::default()
    }];
    let cursors = Cursors {
      at: [Some([0.5, 3.0]), None],
      trigger: Some(Trigger {
        series: "a".to_string(),
        edge: Edge::Rising,
      }),
      ..Default::default()
    };
    let rows = legend_rows(&cursors, &series, [false, false]);
    assert_eq!(rows[0].small, vec!["trigger a ⏶ 3"]);
    assert_eq!(rows[1].small, vec!["C1 –"]);

    series[0].sorted = true;
    let rows = legend_rows(&cursors, &series, [false, false]);
    assert_eq!(rows[1].small, vec!["C1 5"]);

    let none = Cursors::default();
    assert!(legend_rows(&none, &series, [false, false]).is_empty());
  }

  /// Places cursor `index` at the plot point (x, y), through the right-click menu of the x–y plot.
  fn place_cursor(ctx: &egui::Context, app: &mut PlotApp, index: usize, x: f64, y: f64) {
    let at = plot_transform(ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(x, y));
    click_in(ctx, app, at, egui::PointerButton::Secondary);
    let out = whole_settled(ctx, app, 2);
    let item = format!("Cursor C{} here", index + 1);
    click_in(
      ctx,
      app,
      text_starting_at(&out, &item),
      egui::PointerButton::Primary,
    );
    whole_settled(ctx, app, 2);
  }

  /// Two series "a" as the line of a few points, sorted.
  fn line_app() -> (egui::Context, PlotApp) {
    let (ctx, mut app) = app_with(|st| {
      for (x, y) in [(0.0, 0.0), (1.0, 10.0), (2.0, 20.0), (3.0, 30.0)] {
        st.push_point("a", Some(x), y, None).unwrap();
      }
    });
    whole_settled(&ctx, &mut app, 3);
    (ctx, app)
  }

  /// Cursor `i` of `app` with its x in the data, in the view the plot drew last.
  fn cursor_at(ctx: &egui::Context, app: &PlotApp, i: usize) -> [f64; 2] {
    cursors_in_view(app.cursors.at, &plot_transform(ctx, XY_PLOT_ID))[i]
      .expect("the cursor is placed")
  }

  #[test]
  fn cursors_stay_on_screen_while_the_view_follows_the_data() {
    let (ctx, mut app) = line_app();
    place_cursor(&ctx, &mut app, 0, 1.5, 15.0);
    let screen = |ctx: &egui::Context, app: &PlotApp| {
      plot_transform(ctx, XY_PLOT_ID).position_from_point_x(cursor_at(ctx, app, 0)[0])
    };
    let (x_before, at_before) = (cursor_at(&ctx, &app, 0)[0], screen(&ctx, &app));
    {
      let mut st = lock(&app.state);
      for x in 4..8 {
        st.push_point("a", Some(f64::from(x)), f64::from(x) * 10.0, None)
          .unwrap();
      }
    }
    let out = whole_settled(&ctx, &mut app, 3);
    let x_after = cursor_at(&ctx, &app, 0)[0];
    assert!(
      x_after > x_before + 1.0,
      "C1 reads the data now under it: {x_after}"
    );
    assert!(
      (screen(&ctx, &app) - at_before).abs() < 0.5,
      "C1 keeps its place on screen"
    );
    let reading = format!("C1 {}", sig4(x_after * 10.0));
    assert!(
      texts_starting(&out, "C1 ").contains(&reading),
      "the legend reads the new x"
    );
  }

  #[test]
  fn menu_places_cursors_and_the_legend_shows_readouts() {
    let (ctx, mut app) = line_app();
    place_cursor(&ctx, &mut app, 0, 0.5, 5.0);
    place_cursor(&ctx, &mut app, 1, 1.5, 15.0);
    let [c1, c2] = cursors_in_view(app.cursors.at, &plot_transform(&ctx, XY_PLOT_ID));
    assert!(c1.is_some_and(|c| (c[0] - 0.5).abs() < 0.05));
    assert!(c2.is_some_and(|c| (c[0] - 1.5).abs() < 0.05));

    let out = whole_settled(&ctx, &mut app, 2);
    assert!(!texts_starting(&out, "C1 ").is_empty());
    assert_eq!(texts_starting(&out, "Δy ").len(), 1);
    assert_eq!(texts_starting(&out, "Δx ").len(), 1);
  }

  /// The line app with C1 placed at x = 0.5 and a rising trigger on "a" at the level of C1.
  fn level_app() -> (egui::Context, PlotApp) {
    let (ctx, mut app) = line_app();
    place_cursor(&ctx, &mut app, 0, 0.5, 15.0);
    app.cursors.trigger = Some(Trigger {
      series: "a".to_string(),
      edge: Edge::Rising,
    });
    whole_settled(&ctx, &mut app, 3);
    (ctx, app)
  }

  /// Screen point of the level line of `app`, at x = 2.5, away from C1.
  fn on_level(ctx: &egui::Context, app: &PlotApp) -> egui::Pos2 {
    let level = app.cursors.at[0].expect("C1 is placed")[1];
    plot_transform(ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(2.5, level))
  }

  #[test]
  fn dragging_the_level_moves_only_the_level() {
    let (ctx, mut app) = level_app();
    let [f_before, level_before] = app.cursors.at[0].expect("C1 is placed");
    let grab = on_level(&ctx, &app);
    whole_frame(&ctx, &mut app, vec![pointer_moved(grab)]);
    whole_frame(
      &ctx,
      &mut app,
      vec![pointer_moved(grab), pointer_button(grab, true)],
    );
    for i in 1..=5 {
      whole_frame(
        &ctx,
        &mut app,
        vec![pointer_moved(grab + egui::vec2(0.0, 8.0 * i as f32))],
      );
    }
    let end = grab + egui::vec2(0.0, 40.0);
    whole_frame(&ctx, &mut app, vec![pointer_button(end, false)]);
    whole_settled(&ctx, &mut app, 2);

    let [f, level] = app.cursors.at[0].expect("C1 is placed");
    assert_eq!(f, f_before, "the level line moves no x");
    let expected = plot_transform(&ctx, XY_PLOT_ID).value_from_position(end).y;
    assert!(
      level < level_before,
      "dragged down, the level drops: {level}"
    );
    assert!(
      (level - expected).abs() < 0.5,
      "level {level}, expected {expected}"
    );
  }

  #[test]
  fn the_pointer_shows_how_a_line_moves() {
    let (ctx, mut app) = level_app();
    let icon = |ctx: &egui::Context, app: &mut PlotApp, at: egui::Pos2| {
      whole_frame(ctx, app, vec![pointer_moved(at)]);
      whole_frame(ctx, app, vec![pointer_moved(at)])
        .platform_output
        .cursor_icon
    };
    let c1 = plot_transform(&ctx, XY_PLOT_ID)
      .position_from_point(&PlotPoint::new(cursor_at(&ctx, &app, 0)[0], 5.0));
    assert_eq!(icon(&ctx, &mut app, c1), egui::CursorIcon::ResizeHorizontal);
    let level = on_level(&ctx, &app);
    assert_eq!(
      icon(&ctx, &mut app, level),
      egui::CursorIcon::ResizeVertical
    );
    let away = level + egui::vec2(0.0, 60.0);
    let shape = icon(&ctx, &mut app, away);
    assert!(
      ![
        egui::CursorIcon::ResizeHorizontal,
        egui::CursorIcon::ResizeVertical
      ]
      .contains(&shape),
      "no resize pointer away from the lines: {shape:?}"
    );
  }

  #[test]
  fn dragging_a_cursor_moves_it_and_not_the_view() {
    let (ctx, mut app) = line_app();
    place_cursor(&ctx, &mut app, 0, 0.5, 5.0);
    let plot = plot_transform(&ctx, XY_PLOT_ID);
    let bounds = |plot: &PlotTransform| {
      let b = plot.bounds();
      [b.min(), b.max()]
    };
    let before = bounds(&plot);
    let x_before = cursor_at(&ctx, &app, 0)[0];

    let grab = egui::pos2(
      plot.position_from_point_x(x_before),
      plot.frame().center().y,
    );
    whole_frame(&ctx, &mut app, vec![pointer_moved(grab)]);
    whole_frame(
      &ctx,
      &mut app,
      vec![pointer_moved(grab), pointer_button(grab, true)],
    );
    const STEPS: usize = 6;
    let shift = 60.0;
    for i in 1..=STEPS {
      let pos = grab + egui::vec2(shift * i as f32 / STEPS as f32, 0.0);
      whole_frame(&ctx, &mut app, vec![pointer_moved(pos)]);
    }
    let end = grab + egui::vec2(shift, 0.0);
    whole_frame(&ctx, &mut app, vec![pointer_button(end, false)]);
    whole_settled(&ctx, &mut app, 2);

    let per_point = (before[1][0] - before[0][0]) / f64::from(plot.frame().width());
    let moved = cursor_at(&ctx, &app, 0)[0] - x_before;
    let expected = shift as f64 * per_point;
    assert!(
      (moved - expected).abs() < 0.02 * expected,
      "C1 moved {moved}, expected {expected}"
    );
    let after = bounds(&plot_transform(&ctx, XY_PLOT_ID));
    for (a, b) in after.iter().flatten().zip(before.iter().flatten()) {
      assert!(
        (a - b).abs() < EPS,
        "the view moved: {after:?} from {before:?}"
      );
    }
    assert_eq!(app.cursors.dragging, None);
  }

  /// A press of Space, in one frame of the whole window.
  fn press_space(ctx: &egui::Context, app: &mut PlotApp) -> egui::FullOutput {
    let key = |pressed| egui::Event::Key {
      key: egui::Key::Space,
      physical_key: None,
      pressed,
      repeat: false,
      modifiers: egui::Modifiers::NONE,
    };
    whole_frame(ctx, app, vec![key(true), key(false)]);
    whole_settled(ctx, app, 3)
  }

  /// Pushes points of sin(x) at x = i·0.05 for i in `range` to series "s".
  fn push_sine(app: &PlotApp, range: std::ops::Range<i32>) {
    let mut st = lock(&app.state);
    for i in range {
      let x = f64::from(i) * 0.05;
      st.push_point("s", Some(x), x.sin(), None).unwrap();
    }
  }

  #[test]
  fn space_stops_and_runs_the_view() {
    let (ctx, mut app) = line_app();
    assert!(app.follow);
    press_space(&ctx, &mut app);
    assert!(!app.follow, "Space stops following");
    let held = *plot_transform(&ctx, XY_PLOT_ID).bounds();
    {
      let mut st = lock(&app.state);
      st.push_point("a", Some(10.0), 100.0, None).unwrap();
    }
    whole_settled(&ctx, &mut app, 3);
    assert_eq!(
      *plot_transform(&ctx, XY_PLOT_ID).bounds(),
      held,
      "new data does not move it"
    );
    press_space(&ctx, &mut app);
    assert!(app.follow, "Space follows again");
    assert!(plot_transform(&ctx, XY_PLOT_ID).bounds().max()[0] >= 10.0);
  }

  #[test]
  fn space_holds_a_trigger_until_pressed_again() {
    let (ctx, mut app) = app_with(|_| {});
    push_sine(&app, 0..400);
    whole_settled(&ctx, &mut app, 3);
    // A zoomed x, with y still following, as after a zoom on a running trigger.
    let id = egui::Id::new(XY_PLOT_ID);
    let mut memory = PlotMemory::load(&ctx, id).expect("the plot was drawn");
    memory.set_bounds(egui_plot::PlotBounds::from_min_max([0.0, -1.0], [5.0, 1.0]));
    memory.auto_bounds = egui::Vec2b::new(false, true);
    memory.store(&ctx, id);
    app.cursors.at = [Some([0.1, 0.5]), None];
    app.cursors.trigger = Some(Trigger {
      series: "s".to_string(),
      edge: Edge::Rising,
    });
    whole_settled(&ctx, &mut app, 3);
    assert!(app.follow);

    let out = press_space(&ctx, &mut app);
    assert!(app.cursors.stopped);
    assert!(
      texts_starting(&out, "trigger s")
        .iter()
        .any(|t| t.ends_with(" · stopped"))
    );
    let held = plot_transform(&ctx, XY_PLOT_ID).bounds().min()[0];
    push_sine(&app, 400..600);
    whole_settled(&ctx, &mut app, 3);
    assert_eq!(
      plot_transform(&ctx, XY_PLOT_ID).bounds().min()[0],
      held,
      "the trigger holds"
    );

    press_space(&ctx, &mut app);
    assert!(!app.cursors.stopped);
    let [cx, level] = cursor_at(&ctx, &app, 0);
    assert!(
      cx > held + 5.0,
      "the trigger runs on to a later crossing, at {cx}"
    );
    assert!((cx.sin() - level).abs() < 0.02 && cx.cos() > 0.0);
  }

  #[test]
  fn trigger_takes_over_a_following_view() {
    let (ctx, mut app) = app_with(|st| {
      for i in 0..400 {
        let x = i as f64 * 0.05;
        st.push_point("s", Some(x), x.sin(), None).unwrap();
      }
    });
    whole_settled(&ctx, &mut app, 3);
    assert!(app.follow, "a new plot follows its data");
    let (x, y) = (0.55, 0.55f64.sin());
    let at = plot_transform(&ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(x, y));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let out = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_starting_at(&out, "Trigger on s"),
      egui::PointerButton::Primary,
    );
    let out = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_on_top_at(&out, "⏶ Rising"),
      egui::PointerButton::Primary,
    );
    whole_settled(&ctx, &mut app, 5);
    let memory = PlotMemory::load(&ctx, egui::Id::new(XY_PLOT_ID)).expect("the plot was drawn");
    assert!(
      !memory.auto_bounds.x,
      "the trigger holds x instead of following"
    );
    assert!(
      app.cursors.waiting,
      "no window fits a view wider than the data"
    );
    let [cx, level] = cursor_at(&ctx, &app, 0);
    assert!(
      (cx.sin() - level).abs() < 0.02 && cx.cos() > 0.0,
      "C1 at {cx} is no rising crossing of {level}"
    );
    let bounds = *plot_transform(&ctx, XY_PLOT_ID).bounds();
    let before = bounds.min()[0];
    // Zooming in narrows the window; the next frames anchor it on a later crossing.
    let id = egui::Id::new(XY_PLOT_ID);
    let mut memory = PlotMemory::load(&ctx, id).expect("the plot was drawn");
    memory.set_bounds(egui_plot::PlotBounds::from_min_max(
      [before, -1.0],
      [before + 5.0, 1.0],
    ));
    memory.store(&ctx, id);
    whole_settled(&ctx, &mut app, 3);
    let [later, _] = cursor_at(&ctx, &app, 0);
    assert!(!app.cursors.waiting);
    assert!(
      later > cx && (later.sin() - level).abs() < 0.02 && later.cos() > 0.0,
      "C1 at {later}"
    );
  }

  #[test]
  fn trigger_holds_the_crossing_at_the_cursor() {
    let (ctx, mut app) = app_with(|st| {
      for i in 0..400 {
        let x = i as f64 * 0.05;
        st.push_point("s", Some(x), x.sin(), None).unwrap();
      }
    });
    whole_settled(&ctx, &mut app, 3);
    // A trigger needs a view narrower than the data, as a zoomed scope has: x in 0..5, fixed.
    let id = egui::Id::new(XY_PLOT_ID);
    let mut memory = PlotMemory::load(&ctx, id).expect("the plot was drawn");
    memory.set_bounds(egui_plot::PlotBounds::from_min_max([0.0, -1.0], [5.0, 1.0]));
    memory.auto_bounds = egui::Vec2b::new(false, false);
    memory.store(&ctx, id);
    whole_settled(&ctx, &mut app, 2);

    // A data point on the rising slope, at y = sin(0.55), so that the hover snaps to it.
    let (x, y) = (0.55, 0.55f64.sin());
    let at = plot_transform(&ctx, XY_PLOT_ID).position_from_point(&PlotPoint::new(x, y));
    click_in(&ctx, &mut app, at, egui::PointerButton::Secondary);
    let out = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_starting_at(&out, "Trigger on s"),
      egui::PointerButton::Primary,
    );
    let out = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_on_top_at(&out, "⏶ Rising"),
      egui::PointerButton::Primary,
    );
    whole_settled(&ctx, &mut app, 5);
    assert_eq!(
      app.cursors.trigger,
      Some(Trigger {
        series: "s".to_string(),
        edge: Edge::Rising,
      })
    );

    let data: Vec<PlotPoint> = (0..400)
      .map(|i| {
        let x = i as f64 * 0.05;
        PlotPoint::new(x, x.sin())
      })
      .collect();
    let [cx, level] = cursor_at(&ctx, &app, 0);
    let y = value_at(&data, cx).expect("C1 is inside the data");
    assert!(
      (y - level).abs() < 0.02,
      "{y} at {cx} is not the level {level}"
    );
    assert!(cx.cos() > 0.0, "{cx} is not on a rising slope");

    // The data goes on, the view holds, and the trigger moves to a later crossing.
    {
      let mut st = lock(&app.state);
      for i in 400..500 {
        let x = i as f64 * 0.05;
        st.push_point("s", Some(x), x.sin(), None).unwrap();
      }
    }
    whole_settled(&ctx, &mut app, 5);
    let later = cursor_at(&ctx, &app, 0)[0];
    assert!(later > cx, "C1 stayed at {cx}, now {later}");
    let data: Vec<PlotPoint> = (0..500)
      .map(|i| {
        let x = i as f64 * 0.05;
        PlotPoint::new(x, x.sin())
      })
      .collect();
    let y = value_at(&data, later).expect("C1 is inside the data");
    assert!(
      (y - level).abs() < 0.02,
      "{y} at {later} is not the level {level}"
    );
  }

  #[test]
  fn clicking_a_series_in_the_cursor_legend_hides_it() {
    let (ctx, mut app) = line_app();
    place_cursor(&ctx, &mut app, 0, 0.5, 5.0);
    let out = whole_settled(&ctx, &mut app, 2);
    click_in(
      &ctx,
      &mut app,
      text_on_top_at(&out, "a"),
      egui::PointerButton::Primary,
    );
    let hidden = PlotMemory::load(&ctx, egui::Id::new(XY_PLOT_ID))
      .expect("the plot was drawn")
      .hidden_items;
    assert!(hidden.contains(&egui::Id::new("a")));
  }

  #[test]
  #[ignore = "writes PNG files: set COMPLOT_SNAPSHOT_DIR and run with --ignored"]
  fn cursors_snapshot() {
    let Some(dir) = std::env::var_os("COMPLOT_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
      return;
    };
    let (ctx, mut app) = app_with(|st| {
      for i in 0..300 {
        let t = i as f64 * 0.05;
        st.push_point("sine", Some(t), t.sin(), None).unwrap();
        st.push_point("cosine", Some(t), t.cos(), None).unwrap();
      }
    });
    let mut renderer = crate::snapshot::Renderer::default();
    for _ in 0..3 {
      frame_at_2x(&ctx, &mut renderer, &mut app, Vec::new());
    }
    // Zoom to x in 0..8 with the view fixed, as a scope is, so that the trigger holds a window.
    let id = egui::Id::new(XY_PLOT_ID);
    let mut memory = PlotMemory::load(&ctx, id).expect("the plot was drawn");
    memory.set_bounds(egui_plot::PlotBounds::from_min_max([0.0, -1.2], [8.0, 1.2]));
    memory.auto_bounds = egui::Vec2b::new(false, false);
    memory.store(&ctx, id);
    app.cursors.at = [Some([0.125, 0.8415]), Some([0.55, -0.8797])];
    app.cursors.trigger = Some(Trigger {
      series: "sine".to_string(),
      edge: Edge::Rising,
    });
    let mut last = None;
    for _ in 0..30 {
      last = Some(frame_at_2x(&ctx, &mut renderer, &mut app, Vec::new()));
    }
    renderer
      .render(&ctx, last.expect("frames ran"))
      .write_png(&dir.join("cursors.png"))
      .expect("the PNG is written");
  }
}
