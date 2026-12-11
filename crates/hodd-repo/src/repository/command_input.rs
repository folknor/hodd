use std::{fmt, str::FromStr};

/// Shell-word parsing for local backend hooks.
pub(crate) struct CommandInput {
    command: String,
    args: Vec<String>,
}

impl CommandInput {
    pub(crate) fn command(&self) -> &str {
        &self.command
    }

    pub(crate) fn args(&self) -> &[String] {
        &self.args
    }

    /// Applies `f` to every already split word, so substituted text cannot change the
    /// argument boundaries.
    pub(crate) fn map_words(&self, mut f: impl FnMut(&str) -> String) -> Self {
        Self {
            command: f(&self.command),
            args: self.args.iter().map(|arg| f(arg)).collect(),
        }
    }
}

impl FromStr for CommandInput {
    type Err = shell_words::ParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let mut words = shell_words::split(input)?.into_iter();
        Ok(Self {
            command: words.next().unwrap_or_default(),
            args: words.collect(),
        })
    }
}

impl fmt::Display for CommandInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&shell_words::join(
            std::iter::once(&self.command).chain(&self.args),
        ))
    }
}
