//! What the user chooses in the Screenshot window. Plain code, no X11.

/// Which part of the screen to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Screen,
    Window,
    Region,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Screen, Mode::Window, Mode::Region];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Screen => "Screen",
            Mode::Window => "Window",
            Mode::Region => "Region",
        }
    }

    pub fn accessible_name(self) -> &'static str {
        match self {
            Mode::Screen => "Capture the whole screen",
            Mode::Window => "Capture a window",
            Mode::Region => "Capture a dragged region",
        }
    }
}

/// How long to wait after the user presses Take screenshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delay {
    Immediate,
    Three,
    Ten,
}

impl Delay {
    pub const ALL: [Delay; 3] = [Delay::Immediate, Delay::Three, Delay::Ten];

    pub fn seconds(self) -> u32 {
        match self {
            Delay::Immediate => 0,
            Delay::Three => 3,
            Delay::Ten => 10,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Delay::Immediate => "No delay",
            Delay::Three => "3 seconds",
            Delay::Ten => "10 seconds",
        }
    }

    pub fn accessible_name(self) -> &'static str {
        match self {
            Delay::Immediate => "Take the screenshot without a delay",
            Delay::Three => "Take the screenshot after 3 seconds",
            Delay::Ten => "Take the screenshot after 10 seconds",
        }
    }
}

/// What the command line asks for at start-up, so a key binding can open the
/// app already set to a mode and, with `--take`, begin the capture at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartOptions {
    pub mode: Option<Mode>,
    pub take: bool,
}

impl StartOptions {
    /// Reads `--mode screen|window|region` and `--take`. Anything else is an
    /// error, so a mistyped key binding says so instead of doing nothing.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--take" => options.take = true,
                "--mode" => {
                    let value = args.next().ok_or("--mode needs screen, window or region")?;
                    options.mode = Some(match value.as_str() {
                        "screen" => Mode::Screen,
                        "window" => Mode::Window,
                        "region" => Mode::Region,
                        other => {
                            return Err(format!(
                                "unknown mode {other}: use screen, window or region"
                            ))
                        }
                    });
                }
                other => return Err(format!("unknown option {other}")),
            }
        }
        // Window mode captures the window that was active before this one
        // started; a new Screenshot window takes the focus, so there is no such
        // window to capture. Refuse the combination instead of saving nothing.
        if options.take && options.mode == Some(Mode::Window) {
            return Err("--take cannot be used with --mode window: use screen or region".into());
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn start_options_read_the_mode_and_take() {
        assert_eq!(StartOptions::parse(&[]), Ok(StartOptions::default()));
        let options = StartOptions::parse(&args(&["--mode", "region", "--take"])).unwrap();
        assert_eq!(options.mode, Some(Mode::Region));
        assert!(options.take);
        let options = StartOptions::parse(&args(&["--mode", "window"])).unwrap();
        assert_eq!((options.mode, options.take), (Some(Mode::Window), false));
    }

    #[test]
    fn window_mode_cannot_start_a_capture_by_itself() {
        let error = StartOptions::parse(&args(&["--mode", "window", "--take"])).unwrap_err();
        assert!(error.contains("--take"), "{error}");
        assert!(StartOptions::parse(&args(&["--take", "--mode", "window"])).is_err());
        assert!(StartOptions::parse(&args(&["--mode", "window"])).is_ok());
    }

    #[test]
    fn start_options_refuse_what_they_do_not_know() {
        assert!(StartOptions::parse(&args(&["--mode"])).is_err());
        assert!(StartOptions::parse(&args(&["--mode", "tall"])).is_err());
        assert!(StartOptions::parse(&args(&["--frobnicate"])).is_err());
    }

    #[test]
    fn delays_have_the_seconds_the_user_chose() {
        let seconds: Vec<u32> = Delay::ALL.iter().map(|delay| delay.seconds()).collect();
        assert_eq!(seconds, vec![0, 3, 10]);
    }

    #[test]
    fn every_choice_has_a_label_and_an_accessible_name() {
        for mode in Mode::ALL {
            assert!(!mode.label().is_empty());
            assert!(!mode.accessible_name().is_empty());
        }
        for delay in Delay::ALL {
            assert!(!delay.label().is_empty());
            assert!(!delay.accessible_name().is_empty());
        }
    }
}
