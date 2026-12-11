//! `noetl serve --check [--offline]`: a preflight of what `noetl serve` would
//! serve with the same flags, without binding a port. It exits non-zero on
//! any problem, so an image build (`RUN noetl serve --check --offline ...`)
//! or a deploy script can stop a bad playbook set early.
//!
//! It reports:
//! - the flag rules `serve` enforces at startup (something to serve, the
//!   playbook directory, a token for `/mcp` and `/api/agents` off loopback);
//! - every playbook that declares `metadata.expose` but cannot be served;
//! - every exposed playbook the local runtime would refuse to run (the same
//!   preflight as `noetl dsl validate --runtime local`), with its warnings;
//! - the MCP tools, agents and (with `--webhooks`) routes with their auth
//!   kind; `auth.kind: none` routes refused on this listener;
//! - unless `--offline`, whether every route credential resolves (the value
//!   is never printed). `--offline` skips that, for builds without access to
//!   Secret Manager or the deploy-time environment.
//!
//! Every problem is fatal, as under `serve --strict` (which the `serve` image
//! runs with); plain `serve` would only warn about some of them.

use anyhow::Result;

use super::{scan, webhook, ServeConfig};
use crate::dsl::validate;

/// Run the check, print the report on stdout, and fail when it found a
/// problem.
pub async fn run(cfg: &ServeConfig, offline: bool) -> Result<()> {
    let problems = report(cfg, offline, &mut std::io::stdout()).await?;
    if problems > 0 {
        anyhow::bail!("serve --check: {problems} problem(s)");
    }
    Ok(())
}

/// Write the report to `out`; returns how many problems it found.
pub async fn report(cfg: &ServeConfig, offline: bool, out: &mut dyn std::io::Write) -> Result<usize> {
    let mut problems: Vec<String> = Vec::new();
    if !cfg.mcp && !cfg.agents && !cfg.webhooks {
        problems.push("nothing to serve: both --no-mcp and --no-agents were given (and no --webhooks)".into());
    }
    if !cfg.listen.ip().is_loopback() && cfg.token.is_none() && (cfg.mcp || cfg.agents) {
        problems.push(format!(
            "{} is not loopback and there is no --token-file: /mcp and /api/agents need one (or --no-mcp --no-agents)",
            cfg.listen
        ));
    }
    if let Some(e) = cfg
        .public_url
        .as_deref()
        .and_then(|u| super::google_oidc::check_public_url(u).err())
    {
        problems.push(e);
    }
    if let Some(e) = cfg
        .google_jwks_url
        .as_deref()
        .and_then(|u| super::google_oidc::check_jwks_url(u).err())
    {
        problems.push(e);
    }
    if !cfg.playbooks.is_dir() {
        problems.push(format!("playbook directory {} does not exist", cfg.playbooks.display()));
        return finish(out, &problems);
    }
    let dir = cfg.playbooks.clone();
    let cat = tokio::task::spawn_blocking(move || scan(&dir)).await?;
    writeln!(out, "serve --check: {} on {}", cfg.playbooks.display(), cfg.listen)?;
    for p in &cat.problems {
        problems.push(format!("not served: {} — {}", p.source, p.reason));
    }
    // Only what these flags would serve: an MCP-only playbook does not fail
    // a webhooks-only image.
    let serves = |p: &&super::Exposed| {
        (cfg.mcp && p.mcp.is_some()) || (cfg.agents && p.agent.is_some()) || (cfg.webhooks && p.webhook.is_some())
    };
    for p in cat.playbooks.iter().filter(serves) {
        // A bundle member is checked from the source the bundle carries (the
        // same preflight its run does), never re-read from disk.
        let bundled = crate::bundle::mounted_for(&p.file).map(|m| m.source_at(&p.file).map(str::to_string));
        let read = match bundled {
            Some(r) => r.map_err(|e| e.to_string()),
            None => std::fs::read_to_string(&p.file).map_err(|e| e.to_string()),
        };
        let content = match read {
            Ok(c) => c,
            Err(e) => {
                problems.push(format!("{}: cannot read {}: {e}", p.path, p.file.display()));
                continue;
            }
        };
        let (errors, warnings) = validate::validate_local(&p.file, &content);
        for e in errors {
            problems.push(format!("{} ({}): {e}", p.path, p.file.display()));
        }
        for w in warnings {
            writeln!(out, "  warning: {} — {w}", p.path)?;
        }
    }
    if cfg.mcp {
        for p in &cat.playbooks {
            if let Some(m) = &p.mcp {
                writeln!(out, "  mcp tool  {} → {}", m.tool, p.path)?;
            }
        }
    }
    if cfg.agents {
        for p in cat.playbooks.iter().filter(|p| p.agent.is_some()) {
            writeln!(out, "  agent     {}", p.path)?;
        }
    }
    if cfg.webhooks {
        let exposure = webhook::Exposure::of(cfg);
        for p in &cat.playbooks {
            let Some(w) = &p.webhook else { continue };
            if let Some(reason) = exposure.refusal(w) {
                problems.push(format!("/hooks/{} ({}): {reason}", w.route, p.path));
                continue;
            }
            let aliases = w.auth.credentials();
            writeln!(
                out,
                "  route     POST /hooks/{} → {} (auth: {}{}{})",
                w.route,
                p.path,
                w.auth_kind(),
                if aliases.is_empty() {
                    String::new()
                } else {
                    format!(", credential: {}", aliases.join(", "))
                },
                if w.records_tasks() {
                    format!(
                        ", mode: {}, persist: {}, retention: {}s",
                        if w.mode == webhook::HookMode::Async {
                            "async"
                        } else {
                            "sync"
                        },
                        w.persist.as_str(),
                        w.retention_secs
                    )
                } else {
                    String::new()
                }
            )?;
            if w.is_pubsub() {
                writeln!(out, "            format: pubsub_push")?;
            }
            if let webhook::WebhookAuth::GoogleOidc(g) = &w.auth {
                writeln!(
                    out,
                    "            audience: {}, service accounts: {}",
                    super::google_oidc::audience(g, cfg.public_url.as_deref(), &w.route).unwrap_or_default(),
                    g.service_accounts.join(", ")
                )?;
            }
            if offline {
                continue;
            }
            for alias in aliases {
                let owned = alias.to_string();
                let resolved = tokio::task::spawn_blocking(move || webhook::resolve_secret(&owned).map(|_| ())).await?;
                if let Err(e) = resolved {
                    let detail = noetl_executor::secret_scrubber::scrub_error_text(&e);
                    problems.push(format!("/hooks/{}: {detail}", w.route));
                }
            }
        }
        if offline {
            writeln!(out, "  credentials: not checked (--offline)")?;
        }
    }
    let served = cat.playbooks.iter().filter(serves).count();
    if served == 0 && problems.is_empty() {
        problems.push("no playbook would be served with these flags".into());
    }
    finish(out, &problems)
}

fn finish(out: &mut dyn std::io::Write, problems: &[String]) -> Result<usize> {
    if problems.is_empty() {
        writeln!(out, "serve --check: ok")?;
    } else {
        for p in problems {
            writeln!(out, "  problem: {p}")?;
        }
    }
    Ok(problems.len())
}
