//! Data model: aesthetic mapping, plot state, and CSV chunk ingestion.
//!
//! Pure logic, no I/O and no GUI, so that it can be unit tested.

use egui_plot::PlotPoint;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

/// Aesthetic mapping from CSV columns to plot aesthetics.
///
/// Column references are header names, or 1-based column indices when no
/// header name matches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aes {
  pub x: Option<String>,
  /// One or more y columns; with several, each becomes its own series.
  pub y: Vec<String>,
  pub g: Option<String>,
  /// Depth, for 3D plots.
  pub z: Option<String>,
}

impl Aes {
  /// Parses a spec like `"x=t y=a,b g=sensor"`. A blank spec is the default mapping.
  pub fn parse(spec: &str) -> Result<Aes, String> {
    let mut aes = Aes::default();
    let mut seen: Vec<&str> = Vec::new();
    for token in spec.split_whitespace() {
      let (key, value) = token
        .split_once('=')
        .ok_or_else(|| format!("expected key=value, got '{token}'"))?;
      let name = match key.to_ascii_lowercase().as_str() {
        "x" => "x",
        "y" => "y",
        "g" | "group" | "color" | "colour" => "g",
        "z" => "z",
        _ => return Err(format!("unknown aesthetic '{key}' (expected x, y, g or z)")),
      };
      if seen.contains(&name) {
        return Err(format!("duplicate aesthetic '{name}'"));
      }
      seen.push(name);
      match name {
        "x" => aes.x = Some(single_column(name, value)?),
        "g" => aes.g = Some(single_column(name, value)?),
        "z" => aes.z = Some(single_column(name, value)?),
        _ => aes.y = y_columns(value)?,
      }
    }
    Ok(aes)
  }

  /// Takes `col` out of y, after it was given to x, g or z. If y would be
  /// empty, it becomes `old`, the column that aesthetic had, unless that is `col`.
  pub fn release_y(&mut self, col: &str, old: Option<String>) {
    let rest: Vec<String> = self
      .y
      .iter()
      .filter(|c| c.as_str() != col)
      .cloned()
      .collect();
    if !rest.is_empty() {
      self.y = rest;
    } else if let Some(old) = old.filter(|o| o != col) {
      self.y = vec![old];
    }
  }

  /// The mapping as command-line options, e.g. `x=t y=a,b g=s`, for pasting
  /// into a shell. Names that are not plain are written as their 1-based
  /// position in `columns`. `None` if y is empty or a column is not in `columns`.
  pub fn to_spec(&self, columns: &[String]) -> Option<String> {
    if self.y.is_empty() {
      return None;
    }
    let text = |r: &str| -> Option<String> {
      let i = columns.iter().position(|c| c == r)?;
      let plain = !r.is_empty() && r.chars().all(|c| c.is_alphanumeric() || "_-.".contains(c));
      [plain.then(|| r.to_string()), Some((i + 1).to_string())]
        .into_iter()
        .flatten()
        .find(|t| column_index(columns, columns.len(), t) == Ok(i))
    };
    let mut parts = Vec::new();
    if let Some(x) = &self.x {
      parts.push(format!("x={}", text(x)?));
    }
    let ys: Vec<String> = self.y.iter().map(|y| text(y)).collect::<Option<_>>()?;
    parts.push(format!("y={}", ys.join(",")));
    if let Some(g) = &self.g {
      parts.push(format!("g={}", text(g)?));
    }
    if let Some(z) = &self.z {
      parts.push(format!("z={}", text(z)?));
    }
    Some(parts.join(" "))
  }
}

/// The name of column `i` if it is non-empty and first at position `i`, else its 1-based number.
fn column_ref(names: &[String], i: usize) -> String {
  match names.get(i) {
    Some(name) if !name.is_empty() && names.iter().position(|n| n == name) == Some(i) => {
      name.clone()
    }
    _ => (i + 1).to_string(),
  }
}

/// How the points of a series are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Geom {
  Points,
  Lines,
  #[default]
  Both,
}

/// What a plot shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Kind {
  /// Series on x–y axes.
  #[default]
  Xy,
  /// A histogram of the y values, by series.
  Hist,
  /// Series in 3D (x, y, z).
  ThreeD,
}

/// A plot type, as given to `-t`. The doc comments are the `--list-types` help.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum PlotType {
  /// Points only
  #[value(name = "point", alias = "points")]
  Point,
  /// Lines only
  #[value(name = "lines", alias = "line")]
  Lines,
  /// Lines and points
  Both,
  /// Histogram of y by group (whole plot)
  Hist,
  /// 3D lines (needs x, y and z)
  #[value(name = "3dl")]
  Lines3d,
  /// 3D points and point clouds (needs x, y and z)
  #[value(name = "3dp")]
  Points3d,
}

impl PlotType {
  /// The plot kind of this type and, except for a histogram, its geometry.
  pub fn kind_geom(self) -> (Kind, Option<Geom>) {
    match self {
      PlotType::Point => (Kind::Xy, Some(Geom::Points)),
      PlotType::Lines => (Kind::Xy, Some(Geom::Lines)),
      PlotType::Both => (Kind::Xy, Some(Geom::Both)),
      PlotType::Hist => (Kind::Hist, None),
      PlotType::Lines3d => (Kind::ThreeD, Some(Geom::Lines)),
      PlotType::Points3d => (Kind::ThreeD, Some(Geom::Points)),
    }
  }
}

/// One plotted series: a group, a y column, or both.
#[derive(Debug, Clone, Default)]
pub struct Series {
  pub name: String,
  pub points: VecDeque<PlotPoint>,
  /// z values, one per point, for a 3D series; `None` for a 2D one. Whether a
  /// series has z is decided by its first point.
  pub z: Option<VecDeque<f64>>,
  /// Next implicit x for points pushed without an x value.
  pub next_index: f64,
  /// True while x never decreases, so that the points are sorted by x.
  pub sorted: bool,
}

/// Rows kept for remapping; the oldest are dropped beyond this.
const RAW_MAX: usize = 1_000_000;

/// A data row or a single point, kept so that a new mapping can redraw it.
#[derive(Debug)]
enum Raw {
  Row {
    names: Arc<Vec<String>>,
    sep: Sep,
    line: Box<str>,
  },
  Point(Box<RowPoint>),
}

/// Appends `item`, dropping the oldest entries so that at most `max` remain.
fn keep(raw: &mut VecDeque<Raw>, item: Raw, max: usize) {
  if max == 0 {
    return;
  }
  while raw.len() >= max {
    raw.pop_front();
  }
  raw.push_back(item);
}

/// Everything a plot server knows, shared between network threads and GUI.
#[derive(Debug, Default)]
pub struct PlotState {
  pub aes: Aes,
  /// Incremented whenever `aes` changes, so chunks re-resolve their columns.
  pub aes_rev: u64,
  /// Last header seen in any chunk; reused by chunks without a header.
  pub header: Option<Vec<String>>,
  /// Series in order of first appearance.
  pub series: Vec<Series>,
  /// Per-series buffer limit, 0 = unlimited. Oldest points are dropped.
  pub max_points: usize,
  /// Number of rows or values rejected so far.
  pub skipped: u64,
  /// Points stored by `push_point` so far. `clear` does not reset it, so a
  /// caller can count its own additions as differences of this value.
  pub accepted: u64,
  /// Axis labels; empty means none.
  pub x_label: String,
  pub y_label: String,
  pub z_label: String,
  /// Window title requested by a client, if any.
  pub title: Option<String>,
  /// Set by a `Close` message; the GUI closes the window when it sees it.
  pub close_requested: bool,
  /// What the plot shows.
  pub kind: Kind,
  /// Geometry of the series that have none of their own in `geoms`.
  pub default_geom: Geom,
  /// Geometry by group, set with `-g G -t TYPE`; may name groups not seen yet.
  pub geoms: HashMap<String, Geom>,
  /// Incremented on every change to the data, so derived views can be cached.
  pub version: u64,
  /// Series name to position in `series`.
  index: HashMap<String, usize>,
  /// True once a client has sent `--aes`; the mapping is then fixed.
  client_aes: bool,
  /// Rows and points of the plot, kept so that a remap can redraw them.
  raw: VecDeque<Raw>,
  /// Column names of the latest row; empty before any CSV row.
  columns: Arc<Vec<String>>,
}

impl PlotState {
  /// Creates an empty state: default mapping, no buffer limit.
  pub fn new() -> Self {
    Self::default()
  }

  /// Replaces the aesthetic mapping; chunks re-resolve their columns on the next row.
  /// The mapping is then fixed by the client, so the rows are not kept.
  pub fn set_aes(&mut self, aes: Aes) {
    self.aes = aes;
    self.aes_rev += 1;
    self.client_aes = true;
    self.raw = VecDeque::new();
  }

  /// Replaces the mapping chosen in the window and redraws the kept rows with it.
  /// Does nothing if a client set the mapping, since the rows are not kept then.
  pub fn remap(&mut self, aes: Aes) {
    if self.client_aes {
      return;
    }
    if self.aes.z.is_some() && aes.z.is_none() && self.kind == Kind::ThreeD {
      self.kind = Kind::Xy;
    }
    self.aes = aes;
    self.aes_rev += 1;
    self.replay();
  }

  /// Redraws the kept rows and points under the current mapping.
  fn replay(&mut self) {
    let raw = std::mem::take(&mut self.raw);
    self.clear();
    // The resolution of the last row, reused while its names are the same.
    let mut cache: Option<(Arc<Vec<String>>, Resolved)> = None;
    for item in &raw {
      match item {
        Raw::Row { names, sep, line } => {
          let fields = split_fields(line, *sep);
          if !cache.as_ref().is_some_and(|(n, _)| Arc::ptr_eq(n, names)) {
            match resolve_labels(self, names, fields.len()) {
              Ok(r) => cache = Some((names.clone(), r)),
              Err(_) => {
                self.skipped += 1;
                continue;
              }
            }
          }
          if let Some((_, r)) = &cache {
            let _ = map_row(self, r, &fields, line, Sink::Plot);
          }
        }
        Raw::Point(p) => {
          let _ = self.push_point(&p.series, p.x, p.y, p.z);
        }
      }
    }
    self.raw = raw;
  }

  /// Appends a point that came from a client, kept so that a remap redraws it.
  pub fn add_point(
    &mut self,
    series: &str,
    x: Option<f64>,
    y: f64,
    z: Option<f64>,
  ) -> Result<(), String> {
    if !self.client_aes {
      let point = RowPoint {
        series: series.to_string(),
        x,
        y,
        z,
      };
      keep(&mut self.raw, Raw::Point(Box::new(point)), RAW_MAX);
    }
    self.push_point(series, x, y, z)
  }

  /// Column names as the window shows them: the name if it is non-empty and
  /// first at its position, else the 1-based position.
  pub fn columns(&self) -> Vec<String> {
    (0..self.columns.len())
      .map(|i| column_ref(&self.columns, i))
      .collect()
  }

  /// The mapping in effect, with every column written out as in `columns()`.
  /// `None` if a client set the mapping or no CSV row has arrived yet.
  pub fn mapping(&self) -> Option<Aes> {
    if self.client_aes || self.columns.is_empty() {
      return None;
    }
    let refs = self.columns();
    let aes = match resolve(&self.aes, &refs, refs.len(), 0) {
      Ok(r) => {
        let name = |i: usize| refs[i].clone();
        Aes {
          x: r.x.map(name),
          y: r.ys.iter().map(|&i| name(i)).collect(),
          g: r.g.map(name),
          z: r.z.map(name),
        }
      }
      Err(_) => self.aes.clone(),
    };
    Some(aes)
  }

  /// Appends a point to a named series, creating the series on first use.
  /// A missing `x` is the series' implicit index. Non-finite values are skipped.
  /// A point whose z does not fit its series or the plot is refused with an
  /// error. Both kinds count in `skipped`.
  pub fn push_point(
    &mut self,
    series: &str,
    x: Option<f64>,
    y: f64,
    z: Option<f64>,
  ) -> Result<(), String> {
    if !finite_point(x, y, z) {
      self.skipped += 1;
      return Ok(());
    }
    if let Some(reason) = self.reject_reason(series, z.is_some()) {
      self.skipped += 1;
      return Err(reason);
    }
    let pos = self.series_pos(series);
    let s = &mut self.series[pos];
    let x = x.unwrap_or(s.next_index);
    if s.points.back().is_some_and(|last| x < last.x) {
      s.sorted = false;
    }
    s.next_index += 1.0;
    s.points.push_back(PlotPoint::new(x, y));
    if let Some(z) = z {
      s.z.get_or_insert_with(VecDeque::new).push_back(z);
    }
    drop_oldest(s, self.max_points);
    self.accepted += 1;
    self.version += 1;
    Ok(())
  }

  /// Removes all series and kept rows; settings, type, header and labels are kept.
  pub fn clear(&mut self) {
    self.series.clear();
    self.index.clear();
    self.raw.clear();
    self.skipped = 0;
    self.version += 1;
  }

  /// Sets the per-series buffer limit (0 = unlimited) and trims existing series.
  pub fn set_max_points(&mut self, n: usize) {
    self.max_points = n;
    for s in &mut self.series {
      drop_oldest(s, n);
    }
    self.version += 1;
  }

  /// Number of points stored across all series.
  pub fn total_points(&self) -> usize {
    self.series.iter().map(|s| s.points.len()).sum()
  }

  /// Applies a `-t` type to the whole plot, or to one group only. Refused
  /// with an error, and nothing changed, if the type does not fit the data.
  pub fn set_type(&mut self, plot_type: PlotType, group: Option<&str>) -> Result<(), String> {
    let (kind, geom) = plot_type.kind_geom();
    if kind == Kind::Hist && group.is_some() {
      return Err("a histogram applies to the whole plot; drop -g".to_string());
    }
    if kind == Kind::ThreeD && !self.all_have_z() {
      let names: Vec<String> = self
        .series
        .iter()
        .filter(|s| s.z.is_none())
        .take(5)
        .map(|s| format!("'{}'", s.name))
        .collect();
      return Err(format!(
        "3D needs z values, but series {} have none (map z in --aes or push points with -z)",
        names.join(", ")
      ));
    }
    self.kind = kind;
    match (geom, group) {
      (Some(geom), None) => {
        self.default_geom = geom;
        self.geoms.clear();
      }
      (Some(geom), Some(group)) => {
        self.geoms.insert(group.to_string(), geom);
      }
      (None, _) => {}
    }
    self.version += 1;
    Ok(())
  }

  /// Geometry series `name` is drawn with: its own, else its group's
  /// (the part before the first `/` of a `group/column` name), else the default.
  pub fn geom_of(&self, name: &str) -> Geom {
    if let Some(&geom) = self.geoms.get(name) {
      return geom;
    }
    if let Some((group, _)) = name.split_once('/')
      && let Some(&geom) = self.geoms.get(group)
    {
      return geom;
    }
    self.default_geom
  }

  /// True if every series has z values (vacuously true with no series).
  pub fn all_have_z(&self) -> bool {
    self.series.iter().all(|s| s.z.is_some())
  }

  /// Renders all points as CSV. The header is `series,x,y`, with a `z` column
  /// after them if any series has z; a series without z gets an empty field.
  pub fn to_csv(&self) -> String {
    let has_z = self.series.iter().any(|s| s.z.is_some());
    let mut out = if has_z {
      String::from("series,x,y,z\n")
    } else {
      String::from("series,x,y\n")
    };
    for s in &self.series {
      let name = csv_quote(&s.name);
      for (i, p) in s.points.iter().enumerate() {
        let _ = write!(out, "{name},{},{}", p.x, p.y);
        if has_z {
          let z = s.z.as_ref().and_then(|z| z.get(i));
          let _ = write!(out, ",{}", z.map(f64::to_string).unwrap_or_default());
        }
        out.push('\n');
      }
    }
    out
  }

  /// Why a point of series `name` would be refused, if it would: a 3D plot
  /// needs z, and a series keeps its z-ness (decided by its first point).
  fn reject_reason(&self, name: &str, has_z: bool) -> Option<String> {
    if self.kind == Kind::ThreeD && !has_z {
      return Some("this plot is 3D: points need a z value".to_string());
    }
    let s = &self.series[*self.index.get(name)?];
    match (s.z.is_some(), has_z) {
      (true, false) => Some(format!("series '{name}' has z values; this point has none")),
      (false, true) => Some(format!(
        "series '{name}' has no z values; this point has one"
      )),
      _ => None,
    }
  }

  /// Position of the series called `name`, appending an empty series if it is new.
  fn series_pos(&mut self, name: &str) -> usize {
    if let Some(&pos) = self.index.get(name) {
      return pos;
    }
    let pos = self.series.len();
    self.series.push(Series {
      name: name.to_string(),
      sorted: true,
      ..Default::default()
    });
    self.index.insert(name.to_string(), pos);
    pos
  }
}

/// Column separator of a chunk, decided by its first line.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Sep {
  Comma,
  Tab,
  Semicolon,
  Whitespace,
}

impl Sep {
  /// Joins `fields` with this separator; a single space for whitespace.
  pub(crate) fn join<'a>(self, fields: impl IntoIterator<Item = &'a str>) -> String {
    let text = match self {
      Sep::Comma => ",",
      Sep::Tab => "\t",
      Sep::Semicolon => ";",
      Sep::Whitespace => " ",
    };
    let mut out = String::new();
    for (i, field) in fields.into_iter().enumerate() {
      if i > 0 {
        out.push_str(text);
      }
      out.push_str(field);
    }
    out
  }
}

/// Column indices of the aesthetic mapping, resolved at aes revision `rev`.
#[derive(Debug)]
struct Resolved {
  rev: u64,
  /// Column of x, `None` for the implicit index.
  x: Option<usize>,
  /// Columns of y, in the order of `Aes::y`.
  ys: Vec<usize>,
  g: Option<usize>,
  /// Column of z, `None` unless the mapping has one.
  z: Option<usize>,
  /// Names of the x, y and z columns, for labels and messages.
  x_name: Option<String>,
  y_names: Vec<String>,
  z_name: Option<String>,
  /// Number of fields a row needs to cover every resolved column.
  needed: usize,
}

/// A point mapped from a row, not yet pushed to the plot.
#[derive(Debug)]
struct RowPoint {
  series: String,
  x: Option<f64>,
  y: f64,
  z: Option<f64>,
}

/// Where the points of a row go.
enum Sink<'a> {
  /// Straight into the plot.
  Plot,
  /// Into the frame being received, shown when the frame ends.
  Frame(&'a mut Vec<RowPoint>),
}

/// Per-connection CSV parsing state: separator, header, resolved columns, frames.
#[derive(Debug, Default)]
pub struct Chunk {
  /// Decided by the first non-ignored line; `None` until then. While it is
  /// `None`, the next non-ignored line is the first one.
  sep: Option<Sep>,
  /// This chunk's header: from its first non-ignored line, or the names of a
  /// `#clear` directive. A first line is a header candidate only without it.
  header: Option<Vec<String>>,
  /// Cached column resolution, valid while its `rev` matches `aes_rev`.
  resolved: Option<Resolved>,
  /// Blank lines end frames while this is set.
  frames: bool,
  /// Points of the frame being received, shown when it ends.
  staged: Vec<RowPoint>,
  /// `state.skipped` when the frame being received began: the rows rejected
  /// since then belong to that frame, and are carried across its swap.
  frame_base: Option<u64>,
  /// Set by a `#clear` directive, until `take_cleared` reads it.
  cleared: bool,
  /// Column names of the rows, as set by the last re-resolution.
  names: Arc<Vec<String>>,
  /// Rows of the frame being received, kept for a remap.
  staged_raw: VecDeque<Raw>,
  /// `state.aes_rev` when the first row of the frame was staged.
  staged_rev: u64,
}

impl Chunk {
  /// Starts a chunk before any of its lines has been seen.
  pub fn new() -> Self {
    Self::default()
  }

  /// Ingests one CSV line into `state`.
  pub fn ingest(&mut self, state: &mut PlotState, line: &str) -> Result<(), String> {
    if self.frames && self.frame_base.is_none() {
      self.frame_base = Some(state.skipped);
    }
    let line = line.trim();
    if line.is_empty() {
      if self.frames {
        self.end_frame(state);
      }
      return Ok(());
    }
    if let Some(names) = clear_directive(line) {
      self.restart(state, names);
      return Ok(());
    }
    if line.starts_with('#') {
      return Ok(());
    }
    let first = self.sep.is_none();
    let sep = *self.sep.get_or_insert_with(|| detect_sep(line));
    let fields = split_fields(line, sep);
    if first && self.header.is_none() && is_header(&fields) {
      state.header = Some(fields.clone());
      self.header = Some(fields);
      return Ok(());
    }

    // Take the cached resolution and put it back after mapping, so that
    // a failed resolution is never cached.
    let resolved = match self.resolved.take() {
      Some(r) if r.rev == state.aes_rev => Ok(r),
      _ => {
        let n = fields.len();
        // The names its rows were kept with must stay when only the mapping changed: another
        // connection may have replaced the shared header since.
        if state.client_aes || self.names.len() < n {
          self.set_names(state, n);
        }
        resolve_labels(state, &self.names, n)
      }
    };
    if !state.client_aes {
      self.keep_row(state, sep, line);
    }
    let resolved = match resolved {
      Ok(r) => r,
      Err(e) => {
        state.skipped += 1;
        return Err(e);
      }
    };
    let sink = if self.frames {
      Sink::Frame(&mut self.staged)
    } else {
      Sink::Plot
    };
    let result = map_row(state, &resolved, &fields, line, sink);
    self.resolved = Some(resolved);
    result
  }

  /// True if a `#clear` directive was ingested since the last call. Resets the flag.
  pub fn take_cleared(&mut self) -> bool {
    std::mem::take(&mut self.cleared)
  }

  /// Turns frame mode on or off. A frame being received stays staged, and
  /// is shown by `finish` or by a blank line in frame mode.
  pub fn set_frames(&mut self, on: bool) {
    self.frames = on;
  }

  /// Shows the frame being received, if any. Call it at the end of a connection.
  pub fn finish(&mut self, state: &mut PlotState) {
    self.end_frame(state);
  }

  /// Sets the column names of rows of `n` fields: this chunk's header, padded
  /// with 1-based numbers, shared with `state.columns` if they are equal.
  fn set_names(&mut self, state: &PlotState, n: usize) {
    let mut names = column_names(self.header.as_deref(), state.header.as_deref(), n);
    names.extend((names.len()..n).map(|i| (i + 1).to_string()));
    self.names = if *state.columns == names {
      state.columns.clone()
    } else {
      Arc::new(names)
    };
  }

  /// Keeps a data row for a remap, in the frame being received if there is one.
  fn keep_row(&mut self, state: &mut PlotState, sep: Sep, line: &str) {
    if !Arc::ptr_eq(&state.columns, &self.names) {
      state.columns = self.names.clone();
    }
    let row = Raw::Row {
      names: self.names.clone(),
      sep,
      line: line.into(),
    };
    if self.frames {
      if self.staged_raw.is_empty() {
        self.staged_rev = state.aes_rev;
        // A remap since the last frame has recounted the skipped rows.
        self.frame_base = Some(state.skipped);
      }
      keep(&mut self.staged_raw, row, RAW_MAX);
    } else {
      keep(&mut state.raw, row, RAW_MAX);
    }
  }

  /// Replaces the plot's data with the staged frame. An empty frame changes nothing.
  fn end_frame(&mut self, state: &mut PlotState) {
    let rows = std::mem::take(&mut self.staged_raw);
    if !rows.is_empty() && !state.client_aes && self.staged_rev != state.aes_rev {
      // The mapping changed while this frame was received: show it in the new one.
      self.staged.clear();
      state.raw = rows;
      state.replay();
    } else {
      // Rows of this frame rejected while it was received; `clear` would lose them.
      let rejected = state
        .skipped
        .saturating_sub(self.frame_base.unwrap_or(state.skipped));
      if !self.staged.is_empty() {
        state.clear();
        state.skipped = rejected;
        for p in self.staged.drain(..) {
          // A refused point is counted in `state.skipped`, as any other is.
          let _ = state.push_point(&p.series, p.x, p.y, p.z);
        }
      }
      if !state.client_aes && !rows.is_empty() {
        state.raw = rows;
      }
    }
    self.frame_base = Some(state.skipped);
  }

  /// Restarts the chunk as if its connection had just begun, after a `#clear`:
  /// clears the plot and drops the frame being received, then forgets the
  /// separator, header and column resolution. `names`, if any, become the header.
  fn restart(&mut self, state: &mut PlotState, names: Vec<String>) {
    state.clear();
    self.sep = None;
    self.header = None;
    self.resolved = None;
    self.names = Arc::default();
    self.staged.clear();
    self.staged_raw.clear();
    self.frame_base = None;
    if !names.is_empty() {
      state.header = Some(names.clone());
      self.header = Some(names);
    }
    self.cleared = true;
  }
}

/// Quotes a series name for CSV if it contains a comma or a double quote.
fn csv_quote(field: &str) -> String {
  if field.contains([',', '"']) {
    format!("\"{}\"", field.replace('"', "\"\""))
  } else {
    field.to_string()
  }
}

/// True if every value of a point is finite; other points are skipped.
fn finite_point(x: Option<f64>, y: f64, z: Option<f64>) -> bool {
  y.is_finite() && x.is_none_or(f64::is_finite) && z.is_none_or(f64::is_finite)
}

/// Drops the oldest points of `s` so that at most `max` remain, with their z
/// values; 0 means unlimited.
fn drop_oldest(s: &mut Series, max: usize) {
  if max > 0 {
    let excess = s.points.len().saturating_sub(max);
    s.points.drain(..excess);
    if let Some(z) = &mut s.z {
      z.drain(..excess);
    }
  }
}

/// Value of a single-column aesthetic (`x` or `g`).
fn single_column(name: &str, value: &str) -> Result<String, String> {
  if value.is_empty() {
    Err(format!("no column given for aesthetic '{name}'"))
  } else if value.contains(',') {
    Err(format!(
      "aesthetic '{name}' takes one column, got '{value}'"
    ))
  } else {
    Ok(value.to_string())
  }
}

/// Value of the `y` aesthetic: a comma-separated list with empty items dropped.
fn y_columns(value: &str) -> Result<Vec<String>, String> {
  let columns: Vec<String> = value
    .split(',')
    .filter(|c| !c.is_empty())
    .map(String::from)
    .collect();
  if columns.is_empty() {
    Err("no column given for aesthetic 'y'".to_string())
  } else {
    Ok(columns)
  }
}

/// Picks the separator from a line: comma, then tab, then semicolon, else whitespace.
pub(crate) fn detect_sep(line: &str) -> Sep {
  if line.contains(',') {
    Sep::Comma
  } else if line.contains('\t') {
    Sep::Tab
  } else if line.contains(';') {
    Sep::Semicolon
  } else {
    Sep::Whitespace
  }
}

/// Splits a line into fields, each trimmed with one pair of quotes removed.
pub(crate) fn split_fields(line: &str, sep: Sep) -> Vec<String> {
  let raw: Vec<&str> = match sep {
    Sep::Comma => line.split(',').collect(),
    Sep::Tab => line.split('\t').collect(),
    Sep::Semicolon => line.split(';').collect(),
    Sep::Whitespace => line.split_whitespace().collect(),
  };
  raw
    .into_iter()
    .map(|f| unquote(f.trim()).to_string())
    .collect()
}

/// The names of a trimmed `#clear` directive, or `None` if `line` is not one.
/// The names follow the keyword, split on commas if there is one, else on
/// whitespace. `#clearance` and `#clear-all` are comments, not directives.
fn clear_directive(line: &str) -> Option<Vec<String>> {
  let rest = line.strip_prefix("#clear")?;
  if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
    return None;
  }
  let rest = rest.trim();
  let raw: Vec<&str> = if rest.contains(',') {
    rest.split(',').collect()
  } else {
    rest.split_whitespace().collect()
  };
  Some(
    raw
      .into_iter()
      .map(|name| unquote(name.trim()))
      .filter(|name| !name.is_empty())
      .map(String::from)
      .collect(),
  )
}

/// A chunk's first line is its header iff no field parses as a number.
pub(crate) fn is_header(fields: &[String]) -> bool {
  fields.iter().all(|f| f.parse::<f64>().is_err())
}

/// Removes one pair of surrounding double quotes, if present.
fn unquote(field: &str) -> &str {
  field
    .strip_prefix('"')
    .and_then(|f| f.strip_suffix('"'))
    .unwrap_or(field)
}

/// Values that mark a missing observation.
fn is_missing(v: &str) -> bool {
  matches!(v, "" | "NA" | "na" | "NaN" | "nan" | "null")
}

/// Column names for a row of `n` fields: this chunk's header, else the last
/// header seen if it has `n` names, else 1-based numbers.
fn column_names(chunk: Option<&[String]>, last: Option<&[String]>, n: usize) -> Vec<String> {
  match (chunk, last) {
    (Some(h), _) => h.to_vec(),
    (None, Some(h)) if h.len() == n => h.to_vec(),
    _ => (1..=n).map(|i| i.to_string()).collect(),
  }
}

/// Resolves the mapping for rows of `n` fields named `names`, and sets the axis labels from it.
fn resolve_labels(state: &mut PlotState, names: &[String], n: usize) -> Result<Resolved, String> {
  let r = resolve(&state.aes, names, n, state.aes_rev)?;
  state.x_label = r.x_name.clone().unwrap_or_else(|| "index".to_string());
  state.y_label = if r.y_names.len() == 1 {
    r.y_names[0].clone()
  } else {
    String::new()
  };
  state.z_label = r.z_name.clone().unwrap_or_default();
  Ok(r)
}

/// Column index of a reference: an exact name first, then a 1-based index.
pub(crate) fn column_index(names: &[String], n: usize, reference: &str) -> Result<usize, String> {
  if let Some(i) = names.iter().position(|name| name == reference) {
    return Ok(i);
  }
  match reference.parse::<usize>() {
    Ok(k) if (1..=n).contains(&k) => Ok(k - 1),
    _ => Err(format!(
      "unknown column '{reference}' (columns: {})",
      names.join(", ")
    )),
  }
}

/// Resolves the aesthetic mapping to column indices for rows of `n` fields.
fn resolve(aes: &Aes, names: &[String], n: usize, rev: u64) -> Result<Resolved, String> {
  let g = aes
    .g
    .as_deref()
    .map(|r| column_index(names, n, r))
    .transpose()?;
  let z = aes
    .z
    .as_deref()
    .map(|r| column_index(names, n, r))
    .transpose()?;
  let (x, ys) = if aes.y.is_empty() {
    let avail: Vec<usize> = (0..n).filter(|i| Some(*i) != g && Some(*i) != z).collect();
    let x = match aes.x.as_deref() {
      Some(r) => Some(column_index(names, n, r)?),
      None if avail.len() >= 2 => Some(avail[0]),
      None => None,
    };
    let ys: Vec<usize> = avail.into_iter().filter(|i| Some(*i) != x).collect();
    if ys.is_empty() {
      return Err("no column left to map to y".to_string());
    }
    (x, ys)
  } else {
    let x = aes
      .x
      .as_deref()
      .map(|r| column_index(names, n, r))
      .transpose()?;
    let ys = aes
      .y
      .iter()
      .map(|r| column_index(names, n, r))
      .collect::<Result<Vec<usize>, String>>()?;
    (x, ys)
  };
  let needed = g
    .iter()
    .chain(&x)
    .chain(&ys)
    .chain(&z)
    .max()
    .map_or(0, |&m| m + 1);
  let name_of = |i: usize| names.get(i).cloned().unwrap_or_else(|| (i + 1).to_string());
  Ok(Resolved {
    rev,
    x_name: x.map(name_of),
    y_names: ys.iter().map(|&i| name_of(i)).collect(),
    z_name: z.map(name_of),
    x,
    ys,
    g,
    z,
    needed,
  })
}

/// Maps one data row to points, sent to `sink`. Rejected rows count as skipped.
fn map_row(
  state: &mut PlotState,
  r: &Resolved,
  fields: &[String],
  line: &str,
  sink: Sink<'_>,
) -> Result<(), String> {
  if fields.len() < r.needed {
    state.skipped += 1;
    return Err(format!(
      "row has {} fields, expected at least {}: '{line}'",
      fields.len(),
      r.needed
    ));
  }

  let x = match r.x {
    None => None,
    Some(i) => {
      let v = fields[i].as_str();
      if is_missing(v) {
        state.skipped += 1;
        return Ok(());
      }
      match v.parse::<f64>() {
        Ok(x) => Some(x),
        Err(_) => {
          state.skipped += 1;
          let col = r.x_name.as_deref().unwrap_or_default();
          return Err(format!("cannot parse x value '{v}' in column '{col}'"));
        }
      }
    }
  };

  let z = match r.z {
    None => None,
    Some(i) => {
      let v = fields[i].as_str();
      if is_missing(v) {
        state.skipped += 1;
        return Ok(());
      }
      match v.parse::<f64>() {
        Ok(z) => Some(z),
        Err(_) => {
          state.skipped += 1;
          let col = r.z_name.as_deref().unwrap_or_default();
          return Err(format!("cannot parse z value '{v}' in column '{col}'"));
        }
      }
    }
  };

  // Parse every y first, so that one bad value rejects the whole row.
  let mut values = Vec::with_capacity(r.ys.len());
  for (k, &i) in r.ys.iter().enumerate() {
    let v = fields[i].as_str();
    if is_missing(v) {
      continue;
    }
    match v.parse::<f64>() {
      Ok(y) => values.push((k, y)),
      Err(_) => {
        state.skipped += 1;
        let col = &r.y_names[k];
        return Err(format!("cannot parse y value '{v}' in column '{col}'"));
      }
    }
  }

  let g = r.g.map(|i| fields[i].as_str());
  let points: Vec<RowPoint> = values
    .into_iter()
    .map(|(k, y)| {
      let ycol = &r.y_names[k];
      let series = match g {
        Some(g) if r.ys.len() > 1 => format!("{g}/{ycol}"),
        Some(g) => g.to_string(),
        None => ycol.clone(),
      };
      RowPoint { series, x, y, z }
    })
    .collect();
  match sink {
    // A frame is checked when it is shown, so its points are only staged.
    Sink::Frame(stage) => stage.extend(points),
    Sink::Plot => {
      // Check every series first, so that one refused point rejects the whole row.
      for p in &points {
        if finite_point(p.x, p.y, p.z)
          && let Some(reason) = state.reject_reason(&p.series, p.z.is_some())
        {
          state.skipped += 1;
          return Err(reason);
        }
      }
      for p in &points {
        state.push_point(&p.series, p.x, p.y, p.z)?;
      }
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Ingests `lines` as one chunk, panicking on the first error.
  fn feed(state: &mut PlotState, lines: &[&str]) {
    let mut chunk = Chunk::new();
    for line in lines {
      chunk.ingest(state, line).unwrap();
    }
  }

  /// Points of the series called `name`, as (x, y) pairs.
  fn points(state: &PlotState, name: &str) -> Vec<(f64, f64)> {
    let series = state
      .series
      .iter()
      .find(|s| s.name == name)
      .unwrap_or_else(|| panic!("no series '{name}'"));
    series.points.iter().map(|p| (p.x, p.y)).collect()
  }

  /// The z values of the series called `name`; `None` if it has no z.
  fn zs(state: &PlotState, name: &str) -> Option<Vec<f64>> {
    state
      .series
      .iter()
      .find(|s| s.name == name)
      .unwrap_or_else(|| panic!("no series '{name}'"))
      .z
      .as_ref()
      .map(|z| z.iter().copied().collect())
  }

  /// Names of all series, in order.
  fn names(state: &PlotState) -> Vec<&str> {
    state.series.iter().map(|s| s.name.as_str()).collect()
  }

  fn aes(spec: &str) -> Aes {
    Aes::parse(spec).unwrap()
  }

  #[test]
  fn aes_parse_valid() {
    let a = aes("x=t y=a g=s");
    assert_eq!(a.x.as_deref(), Some("t"));
    assert_eq!(a.y, ["a"]);
    assert_eq!(a.g.as_deref(), Some("s"));
  }

  #[test]
  fn aes_parse_aliases_and_case() {
    assert_eq!(aes("group=s").g.as_deref(), Some("s"));
    assert_eq!(aes("color=s").g.as_deref(), Some("s"));
    assert_eq!(aes("colour=s").g.as_deref(), Some("s"));
    assert_eq!(aes("Group=s").g.as_deref(), Some("s"));
    assert_eq!(aes("X=t Y=a G=s"), aes("x=t y=a g=s"));
  }

  #[test]
  fn aes_parse_multiple_y() {
    assert_eq!(aes("y=a,b").y, ["a", "b"]);
    assert_eq!(aes("y=a,,b").y, ["a", "b"]);
    assert_eq!(aes("y=,a,").y, ["a"]);
  }

  #[test]
  fn aes_parse_empty_spec_is_default() {
    assert_eq!(aes(""), Aes::default());
    assert_eq!(aes("  \t "), Aes::default());
  }

  #[test]
  fn aes_parse_z() {
    assert_eq!(aes("z=c").z.as_deref(), Some("c"));
    assert_eq!(aes("Z=c"), aes("z=c"));
    assert_eq!(aes("x=t y=a z=c").z.as_deref(), Some("c"));
    assert!(Aes::parse("z=").is_err());
    assert!(Aes::parse("z=a,b").is_err());
    assert_eq!(
      Aes::parse("z=a z=b").unwrap_err(),
      "duplicate aesthetic 'z'"
    );
  }

  #[test]
  fn aes_parse_errors() {
    assert!(Aes::parse("x").is_err());
    assert_eq!(
      Aes::parse("foo=1").unwrap_err(),
      "unknown aesthetic 'foo' (expected x, y, g or z)"
    );
    assert_eq!(
      Aes::parse("x=a x=b").unwrap_err(),
      "duplicate aesthetic 'x'"
    );
    assert_eq!(
      Aes::parse("g=a color=b").unwrap_err(),
      "duplicate aesthetic 'g'"
    );
    assert!(Aes::parse("y=").is_err());
    assert!(Aes::parse("y=,,").is_err());
    assert!(Aes::parse("x=").is_err());
    assert!(Aes::parse("x=a,b").is_err());
    assert!(Aes::parse("g=").is_err());
    assert!(Aes::parse("g=a,b").is_err());
  }

  #[test]
  fn header_with_default_mapping() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b", "0,1,2", "1,3,4"]);
    assert_eq!(names(&state), ["a", "b"]);
    assert_eq!(points(&state, "a"), [(0.0, 1.0), (1.0, 3.0)]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0)]);
    assert_eq!(state.x_label, "t");
    assert_eq!(state.y_label, "");
    assert_eq!(state.skipped, 0);
    assert_eq!(state.total_points(), 4);
  }

  #[test]
  fn single_column_uses_index_as_x() {
    let mut state = PlotState::new();
    feed(&mut state, &["v", "5", "7"]);
    assert_eq!(points(&state, "v"), [(0.0, 5.0), (1.0, 7.0)]);
    assert_eq!(state.x_label, "index");
    assert_eq!(state.y_label, "v");
  }

  #[test]
  fn no_header_uses_numeric_names() {
    let mut state = PlotState::new();
    feed(&mut state, &["1,2,3", "4,5,6"]);
    assert_eq!(names(&state), ["2", "3"]);
    assert_eq!(points(&state, "3"), [(1.0, 3.0), (4.0, 6.0)]);
    assert_eq!(state.x_label, "1");
  }

  #[test]
  fn no_header_maps_aes_by_index() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=1 y=3"));
    feed(&mut state, &["1,2,3", "2,5,6"]);
    assert_eq!(names(&state), ["3"]);
    assert_eq!(points(&state, "3"), [(1.0, 3.0), (2.0, 6.0)]);
    assert_eq!(state.x_label, "1");
    assert_eq!(state.y_label, "3");
  }

  #[test]
  fn header_is_reused_by_later_chunks() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b"]);
    feed(&mut state, &["0,1,2"]);
    assert_eq!(names(&state), ["a", "b"]);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(state.x_label, "t");
  }

  #[test]
  fn header_of_other_length_is_not_reused() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b"]);
    feed(&mut state, &["0,1"]);
    assert_eq!(names(&state), ["2"]);
    assert_eq!(points(&state, "2"), [(0.0, 1.0)]);
    assert_eq!(state.x_label, "1");
    assert_eq!(state.y_label, "2");
  }

  #[test]
  fn column_references_fall_back_to_index() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=1 y=3"));
    feed(&mut state, &["t,a,b", "0,1,2"]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0)]);
    assert_eq!(state.x_label, "t");
    assert_eq!(state.y_label, "b");
  }

  #[test]
  fn multiple_y_with_group_names_series_group_slash_column() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=t y=a,b g=s"));
    feed(&mut state, &["s,t,a,b", "k1,0,1,2", "k2,1,3,4"]);
    assert_eq!(names(&state), ["k1/a", "k1/b", "k2/a", "k2/b"]);
    assert_eq!(points(&state, "k1/a"), [(0.0, 1.0)]);
    assert_eq!(points(&state, "k2/b"), [(1.0, 4.0)]);
    assert_eq!(state.y_label, "");
  }

  #[test]
  fn single_y_with_group_names_series_by_group() {
    let mut state = PlotState::new();
    state.set_aes(aes("y=a g=s"));
    feed(&mut state, &["s,t,a", "k1,0,1", "k2,1,3"]);
    assert_eq!(names(&state), ["k1", "k2"]);
    assert_eq!(points(&state, "k2"), [(0.0, 3.0)]);
    assert_eq!(state.x_label, "index");
    assert_eq!(state.y_label, "a");
  }

  #[test]
  fn tab_semicolon_and_whitespace_separators() {
    for lines in [
      ["t\ta\tb", "0\t1\t2"],
      ["t;a;b", "0;1;2"],
      ["t  a b", "0 1   2"],
    ] {
      let mut state = PlotState::new();
      feed(&mut state, &lines);
      assert_eq!(names(&state), ["a", "b"], "lines: {lines:?}");
      assert_eq!(points(&state, "b"), [(0.0, 2.0)], "lines: {lines:?}");
      assert_eq!(state.x_label, "t", "lines: {lines:?}");
    }
  }

  #[test]
  fn separator_is_fixed_by_first_line() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "1,2").unwrap();
    let err = chunk.ingest(&mut state, "3 4").unwrap_err();
    assert_eq!(err, "row has 1 fields, expected at least 2: '3 4'");
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn surrounding_quotes_are_removed() {
    let mut state = PlotState::new();
    feed(&mut state, &[r#""t", "a""#, r#""0", 1"#]);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(state.x_label, "t");
  }

  #[test]
  fn comments_and_blank_lines_are_ignored() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    let lines = [
      "# a comment",
      "",
      "   ",
      "\r",
      "t,a",
      "# not a header",
      "0,1",
      "  # indented",
      "1,2",
    ];
    for line in lines {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(state.header, Some(vec!["t".to_string(), "a".to_string()]));
    assert_eq!(points(&state, "a"), [(0.0, 1.0), (1.0, 2.0)]);
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn header_is_only_accepted_on_first_line() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    assert!(chunk.ingest(&mut state, "t,a,b").is_err());
    assert_eq!(state.header, None);
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn missing_x_skips_row_and_missing_y_skips_point() {
    let mut state = PlotState::new();
    feed(
      &mut state,
      &["t,a,b", "NA,1,2", ",1,2", "0,,2", "nan,3,4", "null,5,6"],
    );
    assert_eq!(names(&state), ["b"]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0)]);
    assert_eq!(state.total_points(), 1);
    // Four rows lost their x; the missing y is not counted.
    assert_eq!(state.skipped, 4);
  }

  #[test]
  fn unparsable_value_rejects_whole_row() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b").unwrap();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    let err = chunk.ingest(&mut state, "1,abc,4").unwrap_err();
    assert_eq!(err, "cannot parse y value 'abc' in column 'a'");
    let err = chunk.ingest(&mut state, "zz,3,4").unwrap_err();
    assert_eq!(err, "cannot parse x value 'zz' in column 't'");
    assert_eq!(state.skipped, 2);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0)]);
  }

  #[test]
  fn short_rows_are_rejected_and_extra_fields_ignored() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b").unwrap();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    let err = chunk.ingest(&mut state, "0,1").unwrap_err();
    assert_eq!(err, "row has 2 fields, expected at least 3: '0,1'");
    chunk.ingest(&mut state, "1,2,3,9").unwrap();
    assert_eq!(state.skipped, 1);
    assert_eq!(points(&state, "a"), [(0.0, 1.0), (1.0, 2.0)]);
  }

  #[test]
  fn unknown_column_lists_columns_and_retries_after_fix() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=t y=zz"));
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b").unwrap();
    let err = chunk.ingest(&mut state, "0,1,2").unwrap_err();
    assert_eq!(err, "unknown column 'zz' (columns: t, a, b)");
    assert_eq!(state.skipped, 1);
    state.set_aes(aes("x=t y=a"));
    chunk.ingest(&mut state, "0,1,2").unwrap();
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn no_column_left_for_y_is_an_error() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=v g=s"));
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "s,v").unwrap();
    let err = chunk.ingest(&mut state, "k,1").unwrap_err();
    assert_eq!(err, "no column left to map to y");
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn changing_aes_mid_chunk_reresolves_columns() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b").unwrap();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    state.set_aes(aes("x=t y=b"));
    chunk.ingest(&mut state, "1,3,4").unwrap();
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0)]);
    assert_eq!(state.y_label, "b");
    assert_eq!(state.aes_rev, 1);
  }

  #[test]
  fn explicit_y_without_x_uses_index() {
    let mut state = PlotState::new();
    state.set_aes(aes("y=b"));
    feed(&mut state, &["t,a,b", "0,1,2", "1,3,4"]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0)]);
    assert_eq!(state.x_label, "index");
    assert_eq!(state.y_label, "b");
  }

  #[test]
  fn non_finite_values_are_skipped() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a", "0,1", "1,inf", "-inf,2"]);
    assert_eq!(state.skipped, 2);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
  }

  #[test]
  fn push_point_uses_implicit_index_per_series() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, None).unwrap();
    state.push_point("a", None, 2.0, None).unwrap();
    state.push_point("b", None, 5.0, None).unwrap();
    state.push_point("a", Some(10.0), 3.0, None).unwrap();
    state.push_point("a", None, 4.0, None).unwrap();
    assert_eq!(names(&state), ["a", "b"]);
    assert_eq!(
      points(&state, "a"),
      [(0.0, 1.0), (1.0, 2.0), (10.0, 3.0), (3.0, 4.0)]
    );
    assert_eq!(points(&state, "b"), [(0.0, 5.0)]);
  }

  #[test]
  fn push_point_skips_non_finite_without_advancing_index() {
    let mut state = PlotState::new();
    state.push_point("a", Some(f64::NAN), 1.0, None).unwrap();
    state.push_point("a", None, f64::INFINITY, None).unwrap();
    assert_eq!(state.skipped, 2);
    assert_eq!(state.total_points(), 0);
    state.push_point("a", None, 1.0, None).unwrap();
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
  }

  #[test]
  fn max_points_drops_oldest_and_set_max_points_trims() {
    let mut state = PlotState::new();
    state.set_max_points(3);
    for i in 0..5 {
      state.push_point("a", None, f64::from(i), None).unwrap();
    }
    assert_eq!(points(&state, "a"), [(2.0, 2.0), (3.0, 3.0), (4.0, 4.0)]);
    assert_eq!(state.total_points(), 3);
    state.set_max_points(1);
    assert_eq!(points(&state, "a"), [(4.0, 4.0)]);
    state.set_max_points(0);
    state.push_point("a", None, 5.0, None).unwrap();
    state.push_point("a", None, 6.0, None).unwrap();
    assert_eq!(state.total_points(), 3);
  }

  #[test]
  fn clear_removes_series_and_keeps_settings() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=t"));
    state.set_max_points(5);
    state.title = Some("demo".to_string());
    state.skipped = 3;
    feed(&mut state, &["t,a", "0,1"]);
    state.clear();
    assert!(state.series.is_empty());
    assert_eq!(state.total_points(), 0);
    assert_eq!(state.skipped, 0);
    assert_eq!(state.aes.x.as_deref(), Some("t"));
    assert_eq!(state.aes_rev, 1);
    assert_eq!(state.max_points, 5);
    assert_eq!(state.title.as_deref(), Some("demo"));
    assert_eq!(state.header, Some(vec!["t".to_string(), "a".to_string()]));
    assert_eq!(state.x_label, "t");
    // The name index was cleared too, so the series is created afresh.
    state.push_point("a", None, 9.0, None).unwrap();
    assert_eq!(names(&state), ["a"]);
    assert_eq!(points(&state, "a"), [(0.0, 9.0)]);
  }

  #[test]
  fn to_csv_lists_points_and_quotes_names() {
    let mut state = PlotState::new();
    assert_eq!(state.to_csv(), "series,x,y\n");
    state.push_point("a", Some(0.0), 1.5, None).unwrap();
    state.push_point("b,c", Some(1.0), 2.0, None).unwrap();
    state.push_point("a", Some(2.0), -3.0, None).unwrap();
    state.push_point("q\"t", None, 4.0, None).unwrap();
    assert_eq!(
      state.to_csv(),
      "series,x,y\na,0,1.5\na,2,-3\n\"b,c\",1,2\n\"q\"\"t\",0,4\n"
    );
  }

  /// Whether the series called `name` is flagged as sorted.
  fn is_sorted(state: &PlotState, name: &str) -> bool {
    state
      .series
      .iter()
      .find(|s| s.name == name)
      .unwrap_or_else(|| panic!("no series '{name}'"))
      .sorted
  }

  #[test]
  fn implicit_index_keeps_series_sorted() {
    let mut state = PlotState::new();
    for _ in 0..4 {
      state.push_point("a", None, 1.0, None).unwrap();
    }
    assert!(is_sorted(&state, "a"));
    // Equal x values are still in order.
    state.push_point("b", Some(2.0), 1.0, None).unwrap();
    state.push_point("b", Some(2.0), 2.0, None).unwrap();
    assert!(is_sorted(&state, "b"));
  }

  #[test]
  fn decreasing_x_clears_sorted_for_good() {
    let mut state = PlotState::new();
    state.push_point("a", Some(1.0), 1.0, None).unwrap();
    state.push_point("a", Some(3.0), 1.0, None).unwrap();
    assert!(is_sorted(&state, "a"));
    state.push_point("a", Some(2.0), 1.0, None).unwrap();
    assert!(!is_sorted(&state, "a"));
    // Larger x values do not restore the flag.
    state.push_point("a", Some(10.0), 1.0, None).unwrap();
    assert!(!is_sorted(&state, "a"));
    // The implicit index can also decrease, after a larger explicit x.
    state.push_point("b", Some(10.0), 1.0, None).unwrap();
    state.push_point("b", None, 1.0, None).unwrap();
    assert!(!is_sorted(&state, "b"));
    // Other series are unaffected.
    state.push_point("c", Some(5.0), 1.0, None).unwrap();
    assert!(is_sorted(&state, "c"));
  }

  #[test]
  fn clear_then_push_gives_sorted_series_again() {
    let mut state = PlotState::new();
    state.push_point("a", Some(2.0), 1.0, None).unwrap();
    state.push_point("a", Some(1.0), 1.0, None).unwrap();
    assert!(!is_sorted(&state, "a"));
    state.clear();
    state.push_point("a", Some(0.0), 1.0, None).unwrap();
    assert!(is_sorted(&state, "a"));
  }

  #[test]
  fn csv_z_column_gives_series_z_values() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=x y=y z=z"));
    feed(&mut state, &["x,y,z", "0,1,2", "1,3,4"]);
    assert_eq!(points(&state, "y"), [(0.0, 1.0), (1.0, 3.0)]);
    assert_eq!(zs(&state, "y"), Some(vec![2.0, 4.0]));
    assert_eq!(state.x_label, "x");
    assert_eq!(state.z_label, "z");
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn z_label_is_empty_without_z() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b", "0,1,2"]);
    assert_eq!(state.z_label, "");
    assert_eq!(zs(&state, "a"), None);
  }

  #[test]
  fn default_mapping_leaves_z_out_of_the_y_columns() {
    let mut state = PlotState::new();
    state.set_aes(aes("z=c"));
    feed(&mut state, &["t,a,c", "0,1,2"]);
    assert_eq!(names(&state), ["a"]);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(zs(&state, "a"), Some(vec![2.0]));
    assert_eq!(state.x_label, "t");
    assert_eq!(state.z_label, "c");
  }

  #[test]
  fn missing_z_skips_row_and_bad_z_is_an_error() {
    let mut state = PlotState::new();
    state.set_aes(aes("x=t y=a z=c"));
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,c").unwrap();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    chunk.ingest(&mut state, "1,3,").unwrap();
    chunk.ingest(&mut state, "2,5,NA").unwrap();
    assert_eq!(state.skipped, 2);
    let err = chunk.ingest(&mut state, "3,7,zz").unwrap_err();
    assert_eq!(err, "cannot parse z value 'zz' in column 'c'");
    assert_eq!(state.skipped, 3);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(zs(&state, "a"), Some(vec![2.0]));
  }

  #[test]
  fn csv_rows_without_z_are_refused_by_a_3d_plot() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Points3d, None).unwrap();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a").unwrap();
    let err = chunk.ingest(&mut state, "0,1").unwrap_err();
    assert_eq!(err, "this plot is 3D: points need a z value");
    assert_eq!(state.skipped, 1);
    assert!(state.series.is_empty());
  }

  #[test]
  fn row_with_a_refused_series_adds_no_points() {
    let mut state = PlotState::new();
    state.push_point("b", None, 1.0, None).unwrap();
    state.set_aes(aes("x=t y=a,b z=c"));
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b,c").unwrap();
    let err = chunk.ingest(&mut state, "0,1,2,3").unwrap_err();
    assert_eq!(err, "series 'b' has no z values; this point has one");
    assert_eq!(state.skipped, 1);
    assert_eq!(names(&state), ["b"]);
    assert_eq!(points(&state, "b"), [(0.0, 1.0)]);
  }

  #[test]
  fn push_point_checks_z_against_the_series() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, None).unwrap();
    state.push_point("b", None, 2.0, Some(5.0)).unwrap();
    assert_eq!(zs(&state, "a"), None);
    assert_eq!(zs(&state, "b"), Some(vec![5.0]));
    let err = state.push_point("a", None, 3.0, Some(1.0)).unwrap_err();
    assert_eq!(err, "series 'a' has no z values; this point has one");
    let err = state.push_point("b", None, 3.0, None).unwrap_err();
    assert_eq!(err, "series 'b' has z values; this point has none");
    assert_eq!(state.skipped, 2);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0)]);
  }

  #[test]
  fn push_point_on_a_3d_plot_needs_z() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Lines3d, None).unwrap();
    let err = state.push_point("a", None, 1.0, None).unwrap_err();
    assert_eq!(err, "this plot is 3D: points need a z value");
    assert_eq!(state.skipped, 1);
    assert!(state.series.is_empty());
    state.push_point("a", None, 1.0, Some(2.0)).unwrap();
    assert_eq!(zs(&state, "a"), Some(vec![2.0]));
  }

  #[test]
  fn non_finite_z_is_skipped_like_other_values() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, Some(1.0)).unwrap();
    assert_eq!(
      state.push_point("a", None, 2.0, Some(f64::INFINITY)),
      Ok(())
    );
    assert_eq!(state.skipped, 1);
    assert_eq!(zs(&state, "a"), Some(vec![1.0]));
  }

  #[test]
  fn max_points_trims_z_with_the_points() {
    let mut state = PlotState::new();
    state.set_max_points(2);
    for i in 0..4 {
      state
        .push_point("a", None, f64::from(i), Some(f64::from(10 * i)))
        .unwrap();
    }
    assert_eq!(points(&state, "a"), [(2.0, 2.0), (3.0, 3.0)]);
    assert_eq!(zs(&state, "a"), Some(vec![20.0, 30.0]));
    state.set_max_points(1);
    assert_eq!(points(&state, "a"), [(3.0, 3.0)]);
    assert_eq!(zs(&state, "a"), Some(vec![30.0]));
  }

  #[test]
  fn version_counts_every_change_to_the_data() {
    let mut state = PlotState::new();
    let v0 = state.version;
    state.push_point("a", None, 1.0, None).unwrap();
    assert_eq!(state.version, v0 + 1);
    // A refused point changes nothing.
    assert!(state.push_point("a", None, 1.0, Some(1.0)).is_err());
    assert_eq!(state.version, v0 + 1);
    state.set_max_points(5);
    assert_eq!(state.version, v0 + 2);
    state.clear();
    assert_eq!(state.version, v0 + 3);
    state.set_type(PlotType::Lines, None).unwrap();
    assert_eq!(state.version, v0 + 4);
  }

  #[test]
  fn set_type_applies_to_the_whole_plot() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, None).unwrap();
    state.set_type(PlotType::Point, None).unwrap();
    assert_eq!(state.kind, Kind::Xy);
    assert_eq!(state.default_geom, Geom::Points);
    assert_eq!(state.geom_of("a"), Geom::Points);
  }

  #[test]
  fn set_type_with_a_group_applies_to_that_group_only() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Lines, None).unwrap();
    state.set_type(PlotType::Point, Some("k")).unwrap();
    assert_eq!(state.kind, Kind::Xy);
    assert_eq!(state.geom_of("k"), Geom::Points);
    assert_eq!(state.geom_of("other"), Geom::Lines);
    assert_eq!(state.geoms.len(), 1);
  }

  #[test]
  fn whole_plot_type_clears_group_types() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Point, Some("k")).unwrap();
    assert_eq!(state.geom_of("k"), Geom::Points);
    state.set_type(PlotType::Lines, None).unwrap();
    assert!(state.geoms.is_empty());
    assert_eq!(state.geom_of("k"), Geom::Lines);
  }

  #[test]
  fn histogram_is_whole_plot_only() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, None).unwrap();
    assert_eq!(
      state.set_type(PlotType::Hist, Some("a")),
      Err("a histogram applies to the whole plot; drop -g".to_string())
    );
    assert_eq!(state.kind, Kind::Xy);
    state.set_type(PlotType::Hist, None).unwrap();
    assert_eq!(state.kind, Kind::Hist);
  }

  #[test]
  fn three_d_is_refused_and_lists_the_series_without_z() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, None).unwrap();
    state.push_point("b", None, 2.0, None).unwrap();
    state.push_point("c", None, 3.0, Some(1.0)).unwrap();
    assert_eq!(
      state.set_type(PlotType::Lines3d, None),
      Err(
        "3D needs z values, but series 'a', 'b' have none (map z in --aes or push points with -z)"
          .to_string()
      )
    );
    assert_eq!(state.kind, Kind::Xy);
  }

  #[test]
  fn three_d_error_lists_at_most_five_series() {
    let mut state = PlotState::new();
    for name in ["a", "b", "c", "d", "e", "f"] {
      state.push_point(name, None, 1.0, None).unwrap();
    }
    assert_eq!(
      state.set_type(PlotType::Points3d, None).unwrap_err(),
      "3D needs z values, but series 'a', 'b', 'c', 'd', 'e' have none (map z in --aes or push points with -z)"
    );
  }

  #[test]
  fn three_d_is_allowed_on_an_empty_plot_and_with_z_everywhere() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Points3d, None).unwrap();
    assert_eq!(state.kind, Kind::ThreeD);
    assert_eq!(state.default_geom, Geom::Points);

    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, Some(2.0)).unwrap();
    state.set_type(PlotType::Lines3d, None).unwrap();
    assert_eq!(state.kind, Kind::ThreeD);
    assert_eq!(state.default_geom, Geom::Lines);
  }

  #[test]
  fn geom_of_falls_back_from_series_to_group_to_default() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Lines, None).unwrap();
    state.set_type(PlotType::Point, Some("k")).unwrap();
    state.set_type(PlotType::Lines, Some("k/a")).unwrap();
    // The series' own entry wins over its group's.
    assert_eq!(state.geom_of("k/a"), Geom::Lines);
    assert_eq!(state.geom_of("k/b"), Geom::Points);
    assert_eq!(state.geom_of("k"), Geom::Points);
    assert_eq!(state.geom_of("kk"), Geom::Lines);
    assert_eq!(state.geom_of("j/b"), Geom::Lines);
  }

  #[test]
  fn to_csv_adds_a_z_column_when_a_series_has_z() {
    let mut state = PlotState::new();
    state.push_point("a", Some(0.0), 1.5, Some(2.0)).unwrap();
    state.push_point("b,c", Some(1.0), 2.0, None).unwrap();
    state.push_point("a", Some(2.0), -3.0, Some(0.5)).unwrap();
    assert_eq!(
      state.to_csv(),
      "series,x,y,z\na,0,1.5,2\na,2,-3,0.5\n\"b,c\",1,2,\n"
    );
  }

  #[test]
  fn all_have_z_looks_at_every_series() {
    let mut state = PlotState::new();
    assert!(state.all_have_z());
    state.push_point("a", None, 1.0, Some(1.0)).unwrap();
    assert!(state.all_have_z());
    state.push_point("b", None, 1.0, None).unwrap();
    assert!(!state.all_have_z());
  }

  #[test]
  fn accepted_counts_stored_points_across_clears() {
    let mut state = PlotState::new();
    state.push_point("a", None, 1.0, None).unwrap();
    state.push_point("a", None, 2.0, None).unwrap();
    state.push_point("a", None, f64::NAN, None).unwrap();
    assert_eq!(state.accepted, 2);
    state.clear();
    assert_eq!(state.accepted, 2);
    state.push_point("a", None, 3.0, None).unwrap();
    assert_eq!(state.accepted, 3);
  }

  #[test]
  fn clear_directive_clears_the_data_and_keeps_the_header() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    for line in ["t,a", "0,1", "#clear", "0,2"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(names(&state), ["a"]);
    assert_eq!(points(&state, "a"), [(0.0, 2.0)]);
    assert_eq!(state.header, Some(vec!["t".to_string(), "a".to_string()]));
    assert_eq!(state.x_label, "t");
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn clear_directive_names_set_the_header() {
    for directive in [
      "#clear t,v",
      "#clear t v",
      "#clear  t ,  v ",
      "#clear \"t\", \"v\"",
      "#clear t,,v,",
      "#clear\tt\tv",
    ] {
      let mut state = PlotState::new();
      let mut chunk = Chunk::new();
      chunk.ingest(&mut state, directive).unwrap();
      assert_eq!(
        state.header,
        Some(vec!["t".to_string(), "v".to_string()]),
        "{directive}"
      );
      // The next line is data, not a header, even though it has no numbers.
      assert_eq!(
        chunk.ingest(&mut state, "a,b").unwrap_err(),
        "cannot parse x value 'a' in column 't'",
        "{directive}"
      );
      chunk.ingest(&mut state, "0,1").unwrap();
      assert_eq!(points(&state, "v"), [(0.0, 1.0)], "{directive}");
    }
  }

  #[test]
  fn clear_directive_without_names_detects_a_header_again() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    for line in ["t,a", "0,1", "#clear", "x,y", "2,3"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(names(&state), ["y"]);
    assert_eq!(points(&state, "y"), [(2.0, 3.0)]);
    assert_eq!(state.x_label, "x");
    assert_eq!(state.header, Some(vec!["x".to_string(), "y".to_string()]));
  }

  #[test]
  fn clear_directive_recovers_from_garbage_that_set_a_wrong_separator() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    // A log line without commas makes the chunk whitespace-separated.
    assert!(chunk.ingest(&mut state, "Starting run 42").is_err());
    chunk.ingest(&mut state, "#clear t,v").unwrap();
    chunk.ingest(&mut state, "0,1").unwrap();
    chunk.ingest(&mut state, "1,2").unwrap();
    assert_eq!(names(&state), ["v"]);
    assert_eq!(points(&state, "v"), [(0.0, 1.0), (1.0, 2.0)]);
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn without_the_directive_the_same_lines_misparse() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    assert!(chunk.ingest(&mut state, "Starting run 42").is_err());
    // Whitespace-separated, and with the cached columns of the first line.
    assert_eq!(
      chunk.ingest(&mut state, "0,1").unwrap_err(),
      "row has 1 fields, expected at least 3: '0,1'"
    );
    assert!(chunk.ingest(&mut state, "1,2").is_err());
    assert!(names(&state).is_empty());
    assert_eq!(state.skipped, 3);
  }

  #[test]
  fn clear_directive_forgets_the_column_resolution() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    for line in ["t,a", "0,1", "#clear v,t", "5,0"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    // The same column indices, but the second column is now named 't'.
    assert_eq!(names(&state), ["t"]);
    assert_eq!(points(&state, "t"), [(5.0, 0.0)]);
  }

  #[test]
  fn clearance_and_clear_all_are_comments() {
    let mut state = PlotState::new();
    feed(
      &mut state,
      &["t,a", "0,1", "#clearance", "#clear-all", "1,2"],
    );
    assert_eq!(points(&state, "a"), [(0.0, 1.0), (1.0, 2.0)]);
    assert_eq!(state.header, Some(vec!["t".to_string(), "a".to_string()]));
  }

  #[test]
  fn take_cleared_reports_each_directive_once() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a").unwrap();
    assert!(!chunk.take_cleared());
    chunk.ingest(&mut state, "#clear").unwrap();
    assert!(chunk.take_cleared());
    assert!(!chunk.take_cleared());
  }

  /// A chunk in frame mode.
  fn framed() -> Chunk {
    let mut chunk = Chunk::new();
    chunk.set_frames(true);
    chunk
  }

  #[test]
  fn frame_rows_are_shown_at_the_blank_line() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,v", "0,1", "1,2"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert!(state.series.is_empty());
    chunk.ingest(&mut state, "").unwrap();
    assert_eq!(points(&state, "v"), [(0.0, 1.0), (1.0, 2.0)]);
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn a_second_frame_replaces_the_first() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,v", "0,1", "1,2", "", "5,9", ""] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(names(&state), ["v"]);
    assert_eq!(points(&state, "v"), [(5.0, 9.0)]);
  }

  #[test]
  fn finish_shows_the_last_frame() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,v", "0,1", "", "0,7"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(points(&state, "v"), [(0.0, 1.0)]);
    chunk.finish(&mut state);
    assert_eq!(points(&state, "v"), [(0.0, 7.0)]);
    // With nothing staged, finish changes nothing.
    let version = state.version;
    chunk.finish(&mut state);
    assert_eq!(state.version, version);
  }

  #[test]
  fn an_empty_frame_keeps_the_previous_one() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,v", "0,1", "", ""] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(points(&state, "v"), [(0.0, 1.0)]);
  }

  #[test]
  fn frame_rejects_are_counted_with_the_frame_they_belong_to() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.set_frames(true);
    for line in [
      "t,v", "0,1", "1,oops", "", "0,2", "1,3", "2,bad", "3,worse", "",
    ] {
      let _ = chunk.ingest(&mut state, line);
    }
    // The frame on display is the second one, with its two rejected rows.
    assert_eq!(state.total_points(), 2);
    assert_eq!(state.skipped, 2);
    // An empty frame keeps the frame on display and its count.
    let _ = chunk.ingest(&mut state, "");
    assert_eq!(state.skipped, 2);
  }

  #[test]
  fn clear_directive_in_a_frame_drops_the_staged_rows() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,v", "0,1", "", "5,5", "#clear t,v", "1,2"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    // The directive cleared the plot at once, and the staged 5,5 is gone.
    assert!(state.series.is_empty());
    chunk.ingest(&mut state, "").unwrap();
    assert_eq!(points(&state, "v"), [(1.0, 2.0)]);
  }

  #[test]
  fn implicit_x_restarts_in_each_frame() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["v", "5", "6", "", "7", ""] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(points(&state, "v"), [(0.0, 7.0)]);
  }

  #[test]
  fn refused_frame_points_are_counted_when_the_frame_is_shown() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,v", "0,1", "1,inf", ""] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert_eq!(points(&state, "v"), [(0.0, 1.0)]);
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn a_3d_frame_without_z_is_refused_at_the_blank_line() {
    let mut state = PlotState::new();
    state.set_type(PlotType::Points3d, None).unwrap();
    let mut chunk = framed();
    for line in ["t,v", "0,1", ""] {
      chunk.ingest(&mut state, line).unwrap();
    }
    assert!(state.series.is_empty());
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn blank_lines_are_ignored_without_frames() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,v", "0,1", "", "1,2", ""]);
    assert_eq!(points(&state, "v"), [(0.0, 1.0), (1.0, 2.0)]);
  }

  #[test]
  fn remap_redraws_existing_rows() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b", "0,1,2", "1,3,4"]);
    assert_eq!(names(&state), ["a", "b"]);
    state.remap(aes("x=t y=b"));
    assert_eq!(names(&state), ["b"]);
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0)]);
    assert_eq!(state.x_label, "t");
    assert_eq!(state.y_label, "b");
    assert_eq!(state.aes_rev, 1);
  }

  #[test]
  fn text_column_is_grouped_by_releasing_it_from_y() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    for line in ["t,sensor,temp", "0,s1,20", "1,s2,21"] {
      let _ = chunk.ingest(&mut state, line);
    }
    // Every row has a text value in y, so all are rejected.
    assert!(state.series.is_empty());
    assert_eq!(state.skipped, 2);
    let mut mapping = state.mapping().unwrap();
    assert_eq!(mapping.y, ["sensor", "temp"]);
    mapping.release_y("sensor", None);
    mapping.g = Some("sensor".to_string());
    state.remap(mapping);
    assert_eq!(names(&state), ["s1", "s2"]);
    assert_eq!(points(&state, "s1"), [(0.0, 20.0)]);
    assert_eq!(points(&state, "s2"), [(1.0, 21.0)]);
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn rows_after_a_remap_use_the_new_mapping_once() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b").unwrap();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    state.remap(aes("x=t y=b"));
    chunk.ingest(&mut state, "1,3,4").unwrap();
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0)]);
    assert!(state.series.iter().all(|s| s.name != "a"));
  }

  #[test]
  fn each_chunk_replays_with_its_own_header_and_separator() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a", "0,1"]);
    feed(&mut state, &["u\tb", "5\t9"]);
    state.remap(aes("y=b"));
    // The first chunk has no column b, so its row is rejected.
    assert_eq!(names(&state), ["b"]);
    // With y given and no x, x is the row index.
    assert_eq!(points(&state, "b"), [(0.0, 9.0)]);
    assert_eq!(state.skipped, 1);
  }

  #[test]
  fn rows_that_fail_the_mapping_are_kept_for_a_later_remap() {
    let mut state = PlotState::new();
    state.remap(aes("y=zz"));
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "t,a,b").unwrap();
    assert!(chunk.ingest(&mut state, "0,1,2").is_err());
    assert_eq!(state.skipped, 1);
    state.remap(aes("x=t y=a"));
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn points_from_add_point_survive_a_remap() {
    let mut state = PlotState::new();
    state.add_point("p", None, 1.0, None).unwrap();
    state.add_point("p", Some(5.0), 2.0, None).unwrap();
    state.remap(Aes::default());
    assert_eq!(names(&state), ["p"]);
    assert_eq!(points(&state, "p"), [(0.0, 1.0), (5.0, 2.0)]);
    // A point pushed without add_point is not kept.
    state.push_point("q", None, 9.0, None).unwrap();
    state.remap(Aes::default());
    assert_eq!(names(&state), ["p"]);
  }

  #[test]
  fn clear_and_the_clear_directive_drop_the_kept_rows() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a", "0,1"]);
    state.add_point("p", None, 1.0, None).unwrap();
    state.clear();
    state.remap(Aes::default());
    assert!(state.series.is_empty());

    let mut chunk = Chunk::new();
    for line in ["t,a", "0,1", "#clear"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    state.remap(Aes::default());
    assert!(state.series.is_empty());
  }

  #[test]
  fn a_remap_redraws_only_the_shown_frame() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,a,b", "0,1,2", "", "5,6,7", ""] {
      chunk.ingest(&mut state, line).unwrap();
    }
    state.remap(aes("x=t y=b"));
    assert_eq!(names(&state), ["b"]);
    assert_eq!(points(&state, "b"), [(5.0, 7.0)]);
  }

  #[test]
  fn a_remap_in_mid_frame_shows_the_whole_frame_in_the_new_mapping() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,a,b", "0,1,2", "", "5,6,7"] {
      chunk.ingest(&mut state, line).unwrap();
    }
    state.remap(aes("x=t y=b"));
    chunk.ingest(&mut state, "6,8,9").unwrap();
    chunk.ingest(&mut state, "").unwrap();
    assert_eq!(names(&state), ["b"]);
    assert_eq!(points(&state, "b"), [(5.0, 7.0), (6.0, 9.0)]);
    assert_eq!(state.skipped, 0);
  }

  #[test]
  fn set_aes_turns_remapping_off_and_keeps_no_rows() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b", "0,1,2"]);
    state.set_aes(aes("x=t"));
    assert!(state.mapping().is_none());
    assert!(state.raw.is_empty());
    state.remap(aes("y=b"));
    assert_eq!(names(&state), ["a", "b"]);
    assert_eq!(state.aes, aes("x=t"));
    feed(&mut state, &["1,3,4"]);
    assert!(state.raw.is_empty());
  }

  #[test]
  fn removing_z_from_a_3d_mapping_returns_to_xy() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,c", "0,1,2"]);
    state.remap(aes("x=t y=a z=c"));
    state.set_type(PlotType::Points3d, None).unwrap();
    assert_eq!(state.kind, Kind::ThreeD);
    state.remap(aes("x=t y=a"));
    assert_eq!(state.kind, Kind::Xy);
    assert_eq!(points(&state, "a"), [(0.0, 1.0)]);
    assert_eq!(zs(&state, "a"), None);
  }

  #[test]
  fn index_as_x_with_explicit_y() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b", "0,1,2", "5,3,4"]);
    state.remap(Aes {
      y: vec!["b".to_string()],
      ..Aes::default()
    });
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0)]);
    assert_eq!(state.x_label, "index");
  }

  #[test]
  fn keep_drops_the_oldest_rows_beyond_max() {
    let mut raw = VecDeque::new();
    for i in 0..5 {
      let row = Raw::Row {
        names: Arc::new(Vec::new()),
        sep: Sep::Comma,
        line: i.to_string().into(),
      };
      keep(&mut raw, row, 3);
    }
    let lines: Vec<String> = raw
      .iter()
      .map(|r| match r {
        Raw::Row { line, .. } => line.to_string(),
        Raw::Point(_) => String::new(),
      })
      .collect();
    assert_eq!(lines, ["2", "3", "4"]);
    let point = Raw::Point(Box::new(RowPoint {
      series: "p".to_string(),
      x: None,
      y: 0.0,
      z: None,
    }));
    keep(&mut raw, point, 0);
    assert_eq!(raw.len(), 3);
  }

  #[test]
  fn mapping_writes_out_every_column_as_a_spec() {
    let mut state = PlotState::new();
    assert!(state.mapping().is_none());
    feed(&mut state, &["t,a,b", "0,1,2"]);
    let mapping = state.mapping().unwrap();
    assert_eq!(mapping, aes("x=t y=a,b"));
    assert_eq!(mapping.to_spec(&state.columns()).unwrap(), "x=t y=a,b");
  }

  #[test]
  fn to_spec_quotes_unsafe_names_by_position() {
    let columns: Vec<String> = ["t", "my col", "a$b", "x-1.2"].map(String::from).to_vec();
    let mapping = Aes {
      x: Some("t".to_string()),
      y: vec!["my col".to_string(), "a$b".to_string()],
      g: Some("x-1.2".to_string()),
      z: None,
    };
    assert_eq!(mapping.to_spec(&columns).unwrap(), "x=t y=2,3 g=x-1.2");
    let empty = Aes {
      g: Some("t".to_string()),
      ..Aes::default()
    };
    assert_eq!(empty.to_spec(&columns), None);
    let unknown = Aes {
      y: vec!["nope".to_string()],
      ..Aes::default()
    };
    assert_eq!(unknown.to_spec(&columns), None);
  }

  #[test]
  fn release_y_cases() {
    let mut a = aes("y=a,b,c");
    a.release_y("b", None);
    assert_eq!(a.y, ["a", "c"]);
    // Releasing the only column puts the old one back.
    let mut a = aes("y=a");
    a.release_y("a", Some("s".to_string()));
    assert_eq!(a.y, ["s"]);
    // With no old column, y stays as it was.
    let mut a = aes("y=a");
    a.release_y("a", None);
    assert_eq!(a.y, ["a"]);
    // The old column is not put back if it is the released one.
    let mut a = aes("y=a");
    a.release_y("a", Some("a".to_string()));
    assert_eq!(a.y, ["a"]);
    // A column that is not in y leaves y alone.
    let mut a = aes("y=a,b");
    a.release_y("z", None);
    assert_eq!(a.y, ["a", "b"]);
  }

  #[test]
  fn duplicate_header_names_are_shown_by_position() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,a", "0,1,2"]);
    assert_eq!(state.columns(), ["t", "a", "3"]);
    assert_eq!(state.mapping().unwrap().y, ["a", "3"]);
    state.remap(aes("x=t y=3"));
    assert_eq!(points(&state, "a"), [(0.0, 2.0)]);
  }

  #[test]
  fn a_live_chunk_keeps_its_names_across_a_remap() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b"]);
    let mut live = Chunk::new();
    live.ingest(&mut state, "0,1,2").unwrap();
    feed(&mut state, &["u,c,d", "9,9,9"]);
    live.ingest(&mut state, "1,3,4").unwrap();
    state.remap(aes("x=t y=b"));
    live.ingest(&mut state, "2,5,6").unwrap();
    assert_eq!(points(&state, "b"), [(0.0, 2.0), (1.0, 4.0), (2.0, 6.0)]);
  }

  #[test]
  fn a_short_row_after_a_remap_does_not_hide_columns() {
    let mut state = PlotState::new();
    let mut chunk = Chunk::new();
    chunk.ingest(&mut state, "0,1,2").unwrap();
    state.remap(aes("x=1 y=2"));
    chunk.ingest(&mut state, "1,3").unwrap();
    assert_eq!(state.columns(), ["1", "2", "3"]);
  }

  #[test]
  fn clear_directive_forgets_the_names_of_the_chunk() {
    let mut state = PlotState::new();
    feed(&mut state, &["t,a,b", "0,1,2", "#clear", "u,c", "1,2"]);
    assert_eq!(state.columns(), ["u", "c"]);
  }

  #[test]
  fn a_remap_between_frames_keeps_the_skipped_count_right() {
    let mut state = PlotState::new();
    let mut chunk = framed();
    for line in ["t,k,v", "0,s1,1", "1,s2,2", ""] {
      let _ = chunk.ingest(&mut state, line);
    }
    assert_eq!(state.skipped, 2);
    state.remap(aes("x=t y=v g=k"));
    assert_eq!(state.skipped, 0);
    for line in ["0,s1,1", "1,s2,bad", ""] {
      let _ = chunk.ingest(&mut state, line);
    }
    assert_eq!(state.skipped, 1);
  }
}
