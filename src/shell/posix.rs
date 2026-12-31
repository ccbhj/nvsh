use std::collections::HashMap;
use std::path::PathBuf;

use brush_builtins::{BuiltinSet, default_builtins};
use brush_core::builtins::Registration;
use brush_core::namedoptions::{ShellOptionKind, options as named_options};
use brush_core::{Shell, ShellExtensions};

use crate::shell::rc::expand_rc_path;

/// Parsed shell invocation flags shared by headless execution and interactive sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellInitOptions {
    pub posix: bool,
    pub sh_mode: bool,
    pub login: bool,
    pub no_rc: bool,
    pub no_profile: bool,
    pub force_interactive: bool,
    pub shell_name: Option<String>,
    pub shell_args: Vec<String>,

    // Short-flag overrides (`-X` = `Some(true)`, `+X` = `Some(false)`).
    pub allexport: Option<bool>,   // -a
    pub notify: Option<bool>,      // -b
    pub errexit: Option<bool>,     // -e
    pub noglob: Option<bool>,      // -f
    pub hashall: Option<bool>,     // -h
    pub monitor: Option<bool>,     // -m
    pub noexec: Option<bool>,      // -n
    pub onecmd: Option<bool>,      // -t
    pub nounset: Option<bool>,     // -u
    pub verbose: Option<bool>,     // -v
    pub xtrace: Option<bool>,      // -x
    pub noclobber: Option<bool>,   // -C
    pub braceexpand: Option<bool>, // -B
    pub histexpand: Option<bool>,  // -H
    pub physical: Option<bool>,    // -P

    /// Ordered `set -o <name>` (`true`) / `set +o <name>` (`false`) operations.
    pub o_ops: Vec<(String, bool)>,
}

impl ShellInitOptions {
    /// Return whether POSIX mode is effectively enabled after accounting for `--posix`,
    /// `--sh` / `argv[0]=sh`, and left-to-right `-o posix` / `+o posix` flags.
    pub fn effective_posix(&self) -> bool {
        let mut posix = self.posix || self.sh_mode;
        for (name, enabled) in &self.o_ops {
            if name == "posix" {
                posix = *enabled;
            }
        }
        posix
    }
}

/// Validate whether `name` is a recognized `set -o` option name in `brush-core`.
pub fn validate_set_o_name(name: &str) -> bool {
    named_options(ShellOptionKind::SetO).get(name).is_some()
}

/// Construct the POSIX `sh` builtin table (`BuiltinSet::ShMode`) augmented with the standard
/// regular utilities `echo`, `printf`, `test`, and `[` so POSIX scripts work even with `PATH=""`.
pub fn posix_sh_builtins<SE: ShellExtensions>() -> HashMap<String, Registration<SE>> {
    let mut builtins = default_builtins::<SE>(BuiltinSet::ShMode);
    let mut bash = default_builtins::<SE>(BuiltinSet::BashMode);
    for name in ["echo", "printf", "test", "["] {
        if let Some(reg) = bash.remove(name) {
            builtins.insert(name.to_string(), reg);
        }
    }
    builtins
}

/// Apply CLI short flags, `sh_mode` defaults, and ordered `-o`/`+o` operations to a built shell.
///
/// Overrides `brush-core 0.6`'s hardcoded `extended_globbing = true` and
/// `perform_brace_expansion = true` when `sh_mode` is active.
pub fn apply_runtime_options<SE: ShellExtensions>(shell: &mut Shell<SE>, opts: &ShellInitOptions) {
    let o = shell.options_mut();
    if opts.sh_mode {
        o.sh_mode = true;
        o.perform_brace_expansion = false;
        o.extended_globbing = false;
        // POSIX `sh` expands aliases even in non-interactive shells.
        o.expand_aliases = true;
    }
    if opts.posix || opts.sh_mode {
        o.posix_mode = true;
    }

    if let Some(v) = opts.allexport {
        o.export_variables_on_modification = v;
    }
    if let Some(v) = opts.notify {
        o.notify_job_termination_immediately = v;
    }
    if let Some(v) = opts.errexit {
        o.exit_on_nonzero_command_exit = v;
    }
    if let Some(v) = opts.noglob {
        o.disable_filename_globbing = v;
    }
    if let Some(v) = opts.hashall {
        o.remember_command_locations = v;
    }
    if let Some(v) = opts.monitor {
        o.enable_job_control = v;
    }
    if let Some(v) = opts.noexec {
        o.do_not_execute_commands = v;
    }
    if let Some(v) = opts.onecmd {
        o.exit_after_one_command = v;
    }
    if let Some(v) = opts.nounset {
        o.treat_unset_variables_as_error = v;
    }
    if let Some(v) = opts.verbose {
        o.print_shell_input_lines = v;
    }
    if let Some(v) = opts.xtrace {
        o.print_commands_and_arguments = v;
    }
    if let Some(v) = opts.noclobber {
        o.disallow_overwriting_regular_files_via_output_redirection = v;
    }
    if let Some(v) = opts.braceexpand {
        o.perform_brace_expansion = v;
    }
    if let Some(v) = opts.histexpand {
        o.enable_bang_style_history_substitution = v;
    }
    if let Some(v) = opts.physical {
        o.do_not_resolve_symlinks_when_changing_dir = v;
    }

    let set_o = named_options(ShellOptionKind::SetO);
    for (name, enabled) in &opts.o_ops {
        if let Some(def) = set_o.get(name.as_str()) {
            def.set(o, *enabled);
        }
    }
}

/// Resolve POSIX `$ENV` startup script path from shell environment (with `~` and `$VAR` expansion).
/// Returns `None` when `ENV` is unset or expands to an empty string.
pub fn resolve_posix_env_path<SE: ShellExtensions>(shell: &Shell<SE>) -> Option<PathBuf> {
    let raw = shell.env().get_str("ENV", shell)?;
    if raw.is_empty() {
        return None;
    }
    let expanded = expand_rc_path(&raw, |name| {
        shell
            .env()
            .get_str(name, shell)
            .map(std::borrow::Cow::into_owned)
            .or_else(|| std::env::var(name).ok())
    });
    if expanded.is_empty() {
        None
    } else {
        Some(PathBuf::from(expanded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_posix_respects_order_of_o_flags() {
        let mut opts = ShellInitOptions::default();
        assert!(!opts.effective_posix());

        opts.o_ops.push(("posix".to_string(), true));
        assert!(opts.effective_posix());

        opts.o_ops.push(("posix".to_string(), false));
        assert!(!opts.effective_posix());

        opts.sh_mode = true;
        opts.o_ops.clear();
        assert!(opts.effective_posix());
    }

    #[test]
    fn validate_set_o_name_checks_brush_core_registry() {
        assert!(validate_set_o_name("errexit"));
        assert!(validate_set_o_name("nounset"));
        assert!(validate_set_o_name("pipefail"));
        assert!(validate_set_o_name("posix"));
        assert!(validate_set_o_name("noclobber"));
        assert!(!validate_set_o_name("definitely_not_an_option"));
    }

    #[tokio::test]
    async fn sh_mode_disables_brace_and_extglob_and_keeps_posix_builtins() {
        let opts = ShellInitOptions {
            sh_mode: true,
            posix: true,
            ..Default::default()
        };
        let mut shell = Shell::builder()
            .rc(brush_core::RcLoadBehavior::Skip)
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .posix(true)
            .sh_mode(true)
            .builtins(posix_sh_builtins())
            .build()
            .await
            .expect("build sh shell");
        apply_runtime_options(&mut shell, &opts);

        assert!(shell.options().sh_mode);
        assert!(shell.options().posix_mode);
        assert!(!shell.options().perform_brace_expansion);
        assert!(!shell.options().extended_globbing);
        for name in ["echo", "printf", "test", "["] {
            assert!(
                shell.builtins().get(name).is_some(),
                "missing POSIX utility builtin: {name}"
            );
        }
        assert!(shell.builtins().get("shopt").is_none());
        assert!(shell.builtins().get("declare").is_none());
    }
}
