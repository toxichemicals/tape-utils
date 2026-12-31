use std::fs;

/// Parsed contents of a `build.me` file.
///
/// Supported directives:
///   exec=<command | inline>
///   final=<dir name>
///   dep-on-pkg-apt=<pkg> [pkg...]      (space or comma separated, repeatable)
///   dep-on-pkg-pacman=<pkg> [pkg...]
///   dep-on-command=<cmd> [cmd...]
///   additional-files-to-transfer=<local-path> [=> <remote-relative-path>]
///   inscript { ... }
#[derive(Debug, Clone)]
pub struct BuildConfig {
    /// Optional package name override (`name=`); defaults to the directory name.
    pub name: Option<String>,
    pub exec_val: String,
    pub final_val: String,
    pub script_content: String,
    pub dep_apt: Vec<String>,
    pub dep_pacman: Vec<String>,
    pub dep_commands: Vec<String>,
    /// Extra local files copied into the remote work directory before a deploy build.
    pub additional_files: Vec<String>,
}

impl Default for BuildConfig {
    fn default() -> Self {
        BuildConfig {
            name: None,
            exec_val: "inline".into(),
            final_val: "dist".into(),
            script_content: String::new(),
            dep_apt: vec![],
            dep_pacman: vec![],
            dep_commands: vec![],
            additional_files: vec![],
        }
    }
}

fn split_list(v: &str) -> impl Iterator<Item = String> + '_ {
    v.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

impl BuildConfig {
    pub fn parse_file(path: &str) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|_| format!("Build file '{}' not found in package directory.", path))?;
        Ok(Self::parse_str(&text))
    }

    pub fn parse_str(text: &str) -> Self {
        let mut cfg = BuildConfig::default();
        let mut in_inscript = false;
        let mut script: Vec<String> = vec![];

        for line in text.lines() {
            let stripped = line.trim();

            if in_inscript {
                if stripped == "}" {
                    in_inscript = false;
                } else {
                    script.push(line.to_string());
                }
                continue;
            }

            if stripped.is_empty() || stripped.starts_with('#') {
                continue;
            }

            if let Some(v) = stripped.strip_prefix("name=") {
                let v = v.trim();
                if !v.is_empty() {
                    cfg.name = Some(v.to_string());
                }
            } else if let Some(v) = stripped.strip_prefix("exec=") {
                cfg.exec_val = v.trim().to_string();
            } else if let Some(v) = stripped.strip_prefix("final=") {
                cfg.final_val = v.trim().to_string();
            } else if let Some(v) = stripped.strip_prefix("dep-on-pkg-apt=") {
                cfg.dep_apt.extend(split_list(v));
            } else if let Some(v) = stripped.strip_prefix("dep-on-pkg-pacman=") {
                cfg.dep_pacman.extend(split_list(v));
            } else if let Some(v) = stripped.strip_prefix("dep-on-command=") {
                cfg.dep_commands.extend(split_list(v));
            } else if let Some(v) = stripped.strip_prefix("additional-files-to-transfer=") {
                if !v.trim().is_empty() {
                    cfg.additional_files.push(v.trim().to_string());
                }
            } else if stripped.starts_with("inscript") && stripped.contains('{') {
                let rest = stripped.splitn(2, '{').nth(1).unwrap_or("").trim();
                if let Some(body) = rest.strip_suffix('}') {
                    // one-line form: inscript { cmd }
                    if !body.trim().is_empty() {
                        script.push(body.trim().to_string());
                    }
                } else {
                    in_inscript = true;
                    if !rest.is_empty() {
                        script.push(rest.to_string());
                    }
                }
            }
        }

        cfg.script_content = script.join("\n");
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deps_and_script() {
        let c = BuildConfig::parse_str(
            "final=out\ndep-on-pkg-apt=libssl-dev, zlib1g-dev\ndep-on-pkg-pacman=openssl\ndep-on-command=cargo make\ninscript {\n  echo hi\n}\n",
        );
        assert_eq!(c.final_val, "out");
        assert_eq!(c.dep_apt, vec!["libssl-dev", "zlib1g-dev"]);
        assert_eq!(c.dep_pacman, vec!["openssl"]);
        assert_eq!(c.dep_commands, vec!["cargo", "make"]);
        assert_eq!(c.script_content.trim(), "echo hi");
    }

    #[test]
    fn one_line_inscript() {
        let c = BuildConfig::parse_str("inscript { make }\nexec=inline\n");
        assert_eq!(c.script_content, "make");
    }
}
