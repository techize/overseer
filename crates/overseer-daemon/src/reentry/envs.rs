//! Which environments a shell command names, and whether it writes.

use std::path::Path;

use overseer_proto::EnvName;

use crate::locks::context::Context;
use crate::locks::targets::{match_command, Pattern};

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

/// The environments named by an infrastructure command line, deduped and
/// sorted. A token counts when it is, case-insensitively, `test`, `uat`,
/// `prod` or `production`; tokens are runs of ASCII letters and digits. A
/// line that runs none of `INFRA_TOOLS` names no environment.
pub fn envs_in(line: &str) -> Vec<EnvName> {
    let infra = line
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|tok| INFRA_TOOLS.contains(&tok.to_ascii_lowercase().as_str()));
    if !infra {
        return Vec::new();
    }
    let mut found: Vec<EnvName> = line
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter_map(|tok| match tok.to_ascii_lowercase().as_str() {
            "test" => Some(EnvName::Test),
            "uat" => Some(EnvName::Uat),
            "prod" | "production" => Some(EnvName::Prod),
            _ => None,
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// True when the lock matcher, given the daemon's live `patterns` (the
/// compiled-in ones plus the user's `targets.toml`), sees the line write to
/// a shared target.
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
    fn writes_follow_the_lock_matcher() {
        let patterns = default_patterns();
        assert!(is_write("argocd app sync demo-api-uat", &patterns));
        assert!(!is_write("argocd app diff demo-api-uat", &patterns));
    }
}
