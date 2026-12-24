//! Holds the README's table of config defaults to the code: a documented default that is
//! wrong fails here. A key missing from the table does not.

use std::path::Path;

use anyhow::{Context, Result};

use crate::config::Config;

const README: &str = include_str!("../../../README.md");

/// Leaves every optional key out. The hook and the REST URL give each section a place.
const MINIMAL: &str = r#"
version = 1
[repository]
url = "rest:http://127.0.0.1:9/db/"
password-file = "password"
[backup]
paths = ['/data']
[[hook]]
name = "example"
when = "before-snapshot"
command = ["example"]
"#;

fn parse(document: &toml::Table) -> Result<String> {
    let config = Config::parse(&toml::to_string(document)?, Path::new("hodd.toml"))?;
    Ok(format!("{config:?}"))
}

/// Sets the dotted `key`; `hook` stands for the one configured hook.
fn set(document: &mut toml::Table, key: &str, value: toml::Value) -> Result<()> {
    let mut path: Vec<&str> = key.split('.').collect();
    let name = path.pop().context("empty key")?;
    let mut table = document;
    for section in path {
        let entry = table
            .entry(section)
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let entry = match entry {
            toml::Value::Array(hooks) => hooks.first_mut().context("no hook")?,
            entry => entry,
        };
        table = entry.as_table_mut().context("not a table")?;
    }
    anyhow::ensure!(
        table.insert(name.into(), value).is_none(),
        "{key} is not left out of the minimal config"
    );
    Ok(())
}

#[test]
fn readme_config_defaults_match() -> Result<()> {
    // A backup path is absolute in the platform's own form.
    let minimal = if cfg!(windows) {
        MINIMAL.replace("/data", r"C:\data")
    } else {
        MINIMAL.to_owned()
    };
    let minimal: toml::Table = minimal.parse()?;
    let expected = parse(&minimal)?;
    let rows: Vec<&str> = README
        .lines()
        .skip_while(|line| !line.starts_with("| Key | Default |"))
        .skip(2)
        .take_while(|line| line.starts_with('|'))
        .collect();
    assert!(!rows.is_empty(), "README has no table of defaults");
    for row in rows {
        let mut cells = row.trim_matches('|').split('|');
        let mut cell = || cells.next().map(|c| c.trim().trim_matches('`'));
        let (key, default) = cell().zip(cell()).context("two cells")?;
        let value: toml::Table = format!("value = {default}").parse()?;
        let mut document = minimal.clone();
        set(&mut document, key, value["value"].clone())?;
        let actual = parse(&document).with_context(|| format!("{key} = {default}"))?;
        assert_eq!(actual, expected, "{key} = {default}");
    }
    Ok(())
}
