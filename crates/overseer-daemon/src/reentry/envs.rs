//! Which environments a shell command names, and whether it writes.

use std::path::Path;

use overseer_proto::EnvName;

use crate::locks::context::Context;
use crate::locks::targets::{match_command, segments, Pattern};

/// Answers every placeholder, so a pattern that matches the command counts
/// as a write whatever the machine's repo, branch or cluster is.
struct AnyContext;

impl Context for AnyContext {
    fn repo(&self, _: &Path) -> Option<String> {
        Some("x".into())
    }
    fn branch(&self, _: &Path) -> Option<String> {
        Some("x".into())
    }
    fn argo_ctx(&self) -> Option<String> {
        Some("x".into())
    }
    fn kube_ctx(&self, _: Option<&str>) -> Option<String> {
        Some("x".into())
    }
    fn tf_workspace(&self, _: &Path) -> Option<String> {
        Some("x".into())
    }
}

/// Tools that act on an environment. A line without one names no
/// environment, so `cargo test` is not a test-environment command.
const INFRA_TOOLS: [&str; 9] = [
    "kubectl",
    "helm",
    "argocd",
    "terraform",
    "tofu",
    "aws",
    "linkerd",
    "kustomize",
    "flux",
];

/// Whether `word`, a segment's command word, runs one of `INFRA_TOOLS`,
/// by its file name so `/usr/local/bin/kubectl` counts too.
fn runs_infra(word: &str) -> bool {
    let name = word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase();
    INFRA_TOOLS.contains(&name.as_str())
}

/// The environments named by the infrastructure commands of a line,
/// deduped and sorted. The line is split into its shell commands; only one
/// whose command word is one of `INFRA_TOOLS` names environments, so
/// `cargo test` or `echo kubectl test` names none. A token counts when it
/// is, case-insensitively, `test`, `uat`, `prod` or `production`; tokens are
/// runs of ASCII letters and digits.
pub fn envs_in(line: &str) -> Vec<EnvName> {
    let mut found: Vec<EnvName> = segments(line, Path::new("/"))
        .into_iter()
        .filter(|seg| seg.words.first().is_some_and(|w| runs_infra(w)))
        .flat_map(|seg| {
            seg.text
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter_map(|tok| match tok.to_ascii_lowercase().as_str() {
                    "test" => Some(EnvName::Test),
                    "uat" => Some(EnvName::Uat),
                    "prod" | "production" => Some(EnvName::Prod),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// True when the lock matcher, given the daemon's live `patterns` (the
/// compiled-in ones plus the user's `targets.toml`), sees one of the line's
/// shell commands write to a shared target. The matcher splits the line
/// into its commands and matches each from its command word.
pub fn is_write(line: &str, patterns: &[Pattern]) -> bool {
    !match_command(patterns, line, Path::new("/"), &AnyContext).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::targets::default_patterns;

    #[test]
    fn envs_only_from_infra_commands() {
        assert_eq!(envs_in("cargo test -p demo"), vec![]);
        assert_eq!(
            envs_in("kubectl --context demo-uat top pods"),
            vec![EnvName::Uat]
        );
        assert_eq!(
            envs_in("argocd app diff demo-api-prod"),
            vec![EnvName::Prod]
        );
        assert_eq!(
            envs_in("helm diff upgrade demo-api ./chart -f values-test.yaml"),
            vec![EnvName::Test]
        );
        assert_eq!(envs_in("kubectl get pods"), vec![]);
        assert_eq!(
            envs_in("kubectl rollout status -n PRODUCTION"),
            vec![EnvName::Prod]
        );
    }

    #[test]
    fn envs_only_from_segments_that_run_an_infra_tool() {
        // A tool named anywhere but the command word does not count.
        assert_eq!(envs_in("echo kubectl uat"), vec![]);
        assert_eq!(envs_in("grep -r helm charts/values-prod.yaml"), vec![]);
        // Each command of the line is judged by its own command word.
        assert_eq!(
            envs_in("cargo test && kubectl get pods -n uat"),
            vec![EnvName::Uat]
        );
        assert_eq!(
            envs_in("kubectl get pods -n uat; echo prod"),
            vec![EnvName::Uat]
        );
        assert_eq!(
            envs_in("AWS_PROFILE=x /usr/local/bin/aws s3 ls s3://demo-prod"),
            vec![EnvName::Prod]
        );
    }

    #[test]
    fn writes_are_found_in_any_command_of_the_line() {
        let patterns = default_patterns();
        assert!(is_write(
            "cargo test && argocd app sync demo-api-uat",
            &patterns
        ));
        assert!(!is_write("echo argocd app sync demo-api-uat", &patterns));
    }

    #[test]
    fn writes_follow_the_lock_matcher() {
        let patterns = default_patterns();
        assert!(is_write("argocd app sync demo-api-uat", &patterns));
        assert!(!is_write("argocd app diff demo-api-uat", &patterns));
    }
}
