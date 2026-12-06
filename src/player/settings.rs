use std::{
  borrow::Cow,
  fs,
  io::{self, Write},
  path::Path,
  time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct PictureSettings {
  pub brightness: i32,
  pub contrast: i32,
  pub gamma: i32,
  pub saturation: i32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Scaling {
  Nearest,
  #[default]
  Linear,
  Bicubic,
}

impl Scaling {
  pub fn next(self) -> Self {
    match self {
      Self::Nearest => Self::Linear,
      Self::Linear => Self::Bicubic,
      Self::Bicubic => Self::Nearest,
    }
  }

  pub fn index(self) -> usize {
    match self {
      Self::Nearest => 0,
      Self::Linear => 1,
      Self::Bicubic => 2,
    }
  }

  fn text(self) -> &'static str {
    match self {
      Self::Nearest => "nearest",
      Self::Linear => "linear",
      Self::Bicubic => "bicubic",
    }
  }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
  pub picture: PictureSettings,
  pub volume: i32,
  pub muted: bool,
  pub scaling: Scaling,
  pub view: super::view::ViewTransform,
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      picture: PictureSettings::default(),
      volume: 1000,
      muted: false,
      scaling: Scaling::default(),
      view: super::view::ViewTransform::default(),
    }
  }
}

// Volume is stored in tenths of a percent, so each 2.5% step is exact.
fn parse_volume(value: &str) -> Option<i32> {
  let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
  if fraction.len() != 1 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
    return None;
  }
  let whole: i32 = whole.parse().ok()?;
  let value = whole.checked_mul(10)?.checked_add(fraction.parse().ok()?)?;
  (0..=1000).contains(&value).then_some(value)
}

impl Settings {
  pub fn volume_text(self) -> String {
    if self.volume % 10 == 0 {
      (self.volume / 10).to_string()
    } else {
      format!("{}.{}", self.volume / 10, self.volume % 10)
    }
  }

  pub fn load(path: &Path) -> Self {
    let mut result = Self::default();
    let Some(dir) = crate::window_geometry::directory(path, "toview") else {
      return result;
    };
    let Ok(text) = fs::read_to_string(dir.join("playback/settings.txt")) else {
      return result;
    };
    for line in text.lines() {
      let Some((key, value)) = line.split_once('=') else {
        continue;
      };
      let value = value.trim();
      let number = value.parse::<i32>().ok();
      match key.trim() {
        "brightness" => {
          if let Some(n) = number.filter(|n| (-100..=100).contains(n)) {
            result.picture.brightness = n
          }
        }
        "contrast" => {
          if let Some(n) = number.filter(|n| (-100..=100).contains(n)) {
            result.picture.contrast = n
          }
        }
        "gamma" => {
          if let Some(n) = number.filter(|n| (-100..=100).contains(n)) {
            result.picture.gamma = n
          }
        }
        "saturation" => {
          if let Some(n) = number.filter(|n| (-100..=100).contains(n)) {
            result.picture.saturation = n
          }
        }
        "volume" => {
          if let Some(n) = parse_volume(value) {
            result.volume = n
          }
        }
        "zoom" => {
          if let Ok(n) = value.parse::<f64>() {
            if n.is_finite() && (0.1..=16.0).contains(&n) {
              result.view.zoom = n;
            }
          }
        }
        "offset_x" => {
          if let Ok(n) = value.parse::<f64>() {
            if n.is_finite() && n.abs() <= 1_000_000.0 {
              result.view.offset_x = n;
            }
          }
        }
        "offset_y" => {
          if let Ok(n) = value.parse::<f64>() {
            if n.is_finite() && n.abs() <= 1_000_000.0 {
              result.view.offset_y = n;
            }
          }
        }
        "muted" => match value {
          "true" => result.muted = true,
          "false" => result.muted = false,
          _ => {}
        },
        "scaling" => match value {
          "nearest" => result.scaling = Scaling::Nearest,
          "linear" => result.scaling = Scaling::Linear,
          "bicubic" => result.scaling = Scaling::Bicubic,
          _ => {}
        },
        _ => {}
      }
    }
    result
  }

  pub fn save(self, path: &Path) -> io::Result<()> {
    let dir = crate::window_geometry::directory(path, "toview")
      .ok_or_else(|| io::Error::other("HOME is not an absolute path"))?
      .join("playback");
    fs::create_dir_all(&dir)?;
    let time = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap_or_default()
      .as_nanos();
    let temp = dir.join(format!(".settings.{}-{time}.tmp", std::process::id()));
    let result = (|| {
      let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
      writeln!(
        file,
        "brightness={}\ncontrast={}\ngamma={}\nsaturation={}\nvolume={}\nmuted={}\nscaling={}\nzoom={}\noffset_x={}\noffset_y={}",
        self.picture.brightness,
        self.picture.contrast,
        self.picture.gamma,
        self.picture.saturation,
        self.volume_text(),
        self.muted,
        self.scaling.text(),
        self.view.zoom,
        self.view.offset_x,
        self.view.offset_y
      )?;
      drop(file);
      fs::rename(&temp, dir.join("settings.txt"))
    })();
    if result.is_err() {
      let _ = fs::remove_file(&temp);
    }
    result
  }
}

impl PictureSettings {
  /// Applies the picture settings to a frame's YUV planes. Brightness,
  /// contrast and gamma act on luma through one lookup table; saturation
  /// scales chroma around its neutral value. Both tables respect the frame's
  /// sample range so black and white levels stay where the renderer expects.
  pub fn apply<'a>(self, video: &'a super::media::Video) -> Cow<'a, [u8]> {
    if self == Self::default() {
      return Cow::Borrowed(&video.planes);
    }
    let brightness = self.brightness as f32 / 100.0;
    let contrast = 2_f32.powf(self.contrast as f32 / 100.0);
    let gamma = 2_f32.powf(-self.gamma as f32 / 100.0);
    let saturation = 2_f32.powf(self.saturation as f32 / 100.0);
    let (black, white, chroma_max) = if video.full_range {
      (0.0, 255.0, 255.0)
    } else {
      (16.0, 235.0, 240.0)
    };
    let mut luma = [0_u8; 256];
    for (i, value) in luma.iter_mut().enumerate() {
      let level = ((i as f32 - black) / (white - black) - 0.5) * contrast + 0.5 + brightness;
      *value = (level.clamp(0.0, 1.0).powf(gamma) * (white - black) + black).round() as u8;
    }
    let mut chroma = [0_u8; 256];
    for (i, value) in chroma.iter_mut().enumerate() {
      *value = (128.0 + (i as f32 - 128.0) * saturation)
        .round()
        .clamp(255.0 - chroma_max, chroma_max) as u8;
    }
    let mut result = video.planes.clone();
    let (y, uv) = result.split_at_mut(video.luma().len());
    for sample in y {
      *sample = luma[*sample as usize];
    }
    for sample in uv {
      *sample = chroma[*sample as usize];
    }
    Cow::Owned(result)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn scaling_defaults_to_linear_and_cycles() {
    let mut scaling = Scaling::default();
    assert_eq!(scaling, Scaling::Linear);
    scaling = scaling.next();
    assert_eq!(scaling, Scaling::Bicubic);
    scaling = scaling.next();
    assert_eq!(scaling, Scaling::Nearest);
    assert_eq!(scaling.next(), Scaling::Linear);
  }

  #[test]
  fn volume_uses_exact_tenths_and_reads_old_values() {
    assert_eq!(parse_volume("100"), Some(1000));
    assert_eq!(parse_volume("97.5"), Some(975));
    assert_eq!(parse_volume("100.1"), None);
    assert_eq!(
      Settings {
        volume: 975,
        ..Settings::default()
      }
      .volume_text(),
      "97.5"
    );
  }

  fn frame(planes: Vec<u8>, full_range: bool) -> super::super::media::Video {
    super::super::media::Video {
      number: 1,
      pts: 0,
      duration: 40_000,
      width: 2,
      height: 2,
      aspect: 1.0,
      matrix: Default::default(),
      full_range,
      planes,
    }
  }

  #[test]
  fn neutral_and_modified_planes() {
    let video = frame(vec![16, 128, 235, 60, 128, 200], false);
    assert_eq!(
      PictureSettings::default().apply(&video).as_ref(),
      video.planes
    );
    let brighter = PictureSettings {
      brightness: 20,
      ..Default::default()
    }
    .apply(&video);
    assert!(brighter[0] > 16 && brighter[1] > 128);
    assert_eq!(brighter[2], 235, "white stays at the limited-range ceiling");
    assert_eq!(
      &brighter[4..],
      &[128, 200],
      "brightness leaves chroma alone"
    );
    let desaturated = PictureSettings {
      saturation: -100,
      ..Default::default()
    }
    .apply(&video);
    assert_eq!(&desaturated[..4], &[16, 128, 235, 60]);
    assert_eq!(desaturated[5], 164);
    let full = frame(vec![0, 128, 255, 60, 0, 255], true);
    let saturated = PictureSettings {
      saturation: 100,
      ..Default::default()
    }
    .apply(&full);
    assert_eq!(
      &saturated[4..],
      &[0, 255],
      "chroma clamps to the full range"
    );
  }
}
