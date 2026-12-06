//! Long operations (spec/34-operations.md D8) on the generated
//! `glidex.operation.v1` client, over the Connect protocol: `op list`,
//! `op get`, `op watch` and `op cancel`.

use crate::client::{ApiClient, RpcTransport};
use crate::tenancy::{err, rpc_err, usage};
use crate::vm::enum_word;
use crate::{flag_value, format_unix_time};
use colored::Colorize;
use glidex_api::proto::glidex::operation::v1::*;
use tabled::{Table, Tabled};

const USAGE: &str = "Usage: op list [--kind K] [--target T] [--state running|done|failed|cancelled] [--project P] | op get <id> | op watch <id> | op cancel <id>";

async fn rpc(client: &ApiClient) -> Result<OperationServiceClient<RpcTransport>, String> {
    let t = client.rpc_transport().await.map_err(|e| e.message)?;
    Ok(OperationServiceClient::new(t.clone(), t.config()))
}

/// `running`, `done`, …
pub(crate) fn state(o: &Operation) -> String {
    enum_word(&o.state, "OPERATION_STATE_")
}

/// The state as `--state` takes it.
fn state_of(word: &str) -> Option<OperationState> {
    Some(match word.to_ascii_lowercase().as_str() {
        "running" => OperationState::OPERATION_STATE_RUNNING,
        "done" => OperationState::OPERATION_STATE_DONE,
        "failed" => OperationState::OPERATION_STATE_FAILED,
        "cancelled" | "canceled" => OperationState::OPERATION_STATE_CANCELLED,
        _ => return None,
    })
}

/// `3/10 steps`, or `-` before there is any.
fn progress(o: &Operation) -> String {
    if o.total == 0 && o.done == 0 {
        return "-".into();
    }
    let unit = if o.unit.is_empty() {
        String::new()
    } else {
        format!(" {}", o.unit)
    };
    format!("{}/{}{unit}", o.done, o.total)
}

fn when(secs: u64) -> String {
    if secs == 0 {
        "-".into()
    } else {
        format_unix_time(secs)
    }
}

/// An `op list` row.
#[derive(Debug, Tabled, PartialEq)]
struct Row {
    id: String,
    kind: String,
    target: String,
    state: String,
    progress: String,
    started: String,
    message: String,
}

impl From<&Operation> for Row {
    fn from(o: &Operation) -> Self {
        let mut state = state(o);
        if o.cancel_requested_by.is_some() && state == "running" {
            state = "cancelling".into();
        }
        Row {
            id: o.id.clone(),
            kind: o.kind.clone(),
            target: o.target.clone(),
            state,
            progress: progress(o),
            started: when(o.started_unix),
            message: o.message.clone(),
        }
    }
}

/// What `op get` prints.
fn lines(o: &Operation) -> Vec<String> {
    let mut out = vec![
        format!("Operation: {}", o.id),
        format!("Kind:      {}", o.kind),
        format!("Target:    {}", o.target),
        format!("State:     {}", state(o)),
    ];
    if !o.phase.is_empty() {
        out.push(format!("Phase:     {}", o.phase));
    }
    out.push(format!("Progress:  {}", progress(o)));
    if !o.message.is_empty() {
        out.push(format!("Message:   {}", o.message));
    }
    if o.attempts > 0 {
        out.push(format!(
            "Retries:   {} failed tries, the last: {}",
            o.attempts, o.last_error
        ));
        if o.next_try_unix > 0 && state(o) == "running" {
            out.push(format!("Next try:  {}", when(o.next_try_unix)));
        }
    }
    out.push(format!(
        "Started:   {} by {}",
        when(o.started_unix),
        o.created_by
    ));
    if o.finished_unix > 0 {
        out.push(format!("Finished:  {}", when(o.finished_unix)));
    }
    if o.deadline_unix > 0 {
        out.push(format!("Deadline:  {}", when(o.deadline_unix)));
    }
    if let Some(by) = &o.cancel_requested_by {
        out.push(format!(
            "Cancel:    asked by {by} at {}",
            when(o.cancel_requested_unix)
        ));
    }
    if let Some(p) = &o.project {
        out.push(format!("Project:   {p}"));
    }
    if let Some(t) = &o.tenant {
        out.push(format!("Tenant:    {t}"));
    }
    out
}

/// What `op get` adds for an `evacuate` operation: each VM it means to
/// move, its outcome, why it was left, and its `migrate` child (D35).
fn child_lines(children: &[OperationChild]) -> Vec<String> {
    if children.is_empty() {
        return vec![];
    }
    let mut out = vec!["VMs:".to_string()];
    for c in children {
        let mut l = format!("  {}: {}", c.name, c.outcome);
        if !c.reason.is_empty() {
            l.push_str(&format!(" ({})", c.reason));
        }
        if let Some(op) = &c.operation {
            l.push_str(&format!("; operation {op}"));
        }
        out.push(l);
    }
    out
}

/// One line per change `op watch` prints.
fn watch_line(o: &Operation) -> String {
    let mut l = format!("{}  {}  {}", state(o), progress(o), o.message);
    if o.attempts > 0 && state(o) == "running" {
        l.push_str(&format!("  (retrying: {})", o.last_error));
    }
    l
}

/// `op …`.
pub(crate) async fn op(client: &ApiClient, args: &[&str]) {
    let sub = args.first().copied().unwrap_or("list");
    let id = args.get(1).copied().filter(|a| !a.starts_with("--"));
    match (sub, id) {
        ("list" | "ls", _) => list(client, &args[1.min(args.len())..]).await,
        ("get" | "show", Some(id)) => {
            let c = match rpc(client).await {
                Ok(c) => c,
                Err(e) => return err(e),
            };
            let req = GetOperationRequest {
                id: id.into(),
                ..Default::default()
            };
            match c.get_operation(req).await {
                Ok(r) => {
                    let r = r.into_owned();
                    let o = r.operation.as_option().cloned().unwrap_or_default();
                    for l in lines(&o).into_iter().chain(child_lines(&r.children)) {
                        println!("{l}");
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        ("watch", Some(id)) => watch(client, id).await,
        ("cancel", Some(id)) => {
            // Read first: a cancel that ends the operation at once (an
            // image pull's, D29) is told from one that came too late.
            let was_running = get(client, id).await.is_ok_and(|o| state(&o) == "running");
            match cancel(client, id).await {
                Ok(o) => println!("{}", cancel_line(&o, was_running)),
                Err(e) => err(e),
            }
        }
        _ => usage(USAGE),
    }
}

async fn list(client: &ApiClient, args: &[&str]) {
    let state = match flag_value(args, "--state") {
        Some(s) => match state_of(s) {
            Some(s) => s,
            None => return usage(USAGE),
        },
        None => OperationState::OPERATION_STATE_UNSPECIFIED,
    };
    let req = ListOperationsRequest {
        kind: flag_value(args, "--kind").map(Into::into),
        target: flag_value(args, "--target").map(Into::into),
        state: state.into(),
        project: flag_value(args, "--project").map(Into::into),
        ..Default::default()
    };
    let c = match rpc(client).await {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    match c.list_operations(req).await {
        Ok(r) => {
            let r = r.into_owned();
            if r.operations.is_empty() {
                println!("No operations.");
            } else {
                let rows: Vec<Row> = r.operations.iter().map(Row::from).collect();
                println!("{}", Table::new(rows));
            }
        }
        Err(e) => err(rpc_err(e)),
    }
}

/// Asks operation `id` to stop (`CancelOperation`): answers it as it is
/// then, running with its cancel asked, or ended already.
/// What `op cancel` did: asked a runner to stop, ended the operation
/// itself, or came after it had ended.
fn cancel_line(o: &Operation, was_running: bool) -> String {
    match state(o).as_str() {
        "running" => format!(
            "{} cancel asked; operation {} ends when its runner stops it (op watch {})",
            "OK:".green(),
            o.id,
            o.id
        ),
        "cancelled" if was_running => format!("{} operation {}", "Cancelled:".green(), o.id),
        s => format!("Operation {} has already ended: {s}", o.id),
    }
}

async fn get(client: &ApiClient, id: &str) -> Result<Operation, String> {
    let c = rpc(client).await?;
    let req = GetOperationRequest {
        id: id.into(),
        ..Default::default()
    };
    c.get_operation(req)
        .await
        .map(|r| {
            r.into_owned()
                .operation
                .as_option()
                .cloned()
                .unwrap_or_default()
        })
        .map_err(rpc_err)
}

/// An `evacuate` operation's VMs and their children (D35).
pub(crate) async fn children(client: &ApiClient, id: &str) -> Result<Vec<OperationChild>, String> {
    let c = rpc(client).await?;
    let req = GetOperationRequest {
        id: id.into(),
        ..Default::default()
    };
    c.get_operation(req)
        .await
        .map(|r| r.into_owned().children)
        .map_err(rpc_err)
}

/// The id of the running operation of `kind` on `target`, if any.
pub(crate) async fn running_on(
    client: &ApiClient,
    kind: &str,
    target: &str,
) -> Result<Option<String>, String> {
    let c = rpc(client).await?;
    let req = ListOperationsRequest {
        kind: Some(kind.into()),
        target: Some(target.into()),
        state: OperationState::OPERATION_STATE_RUNNING.into(),
        ..Default::default()
    };
    c.list_operations(req)
        .await
        .map(|r| r.into_owned().operations.first().map(|o| o.id.clone()))
        .map_err(rpc_err)
}

pub(crate) async fn cancel(client: &ApiClient, id: &str) -> Result<Operation, String> {
    let c = rpc(client).await?;
    let req = CancelOperationRequest {
        id: id.into(),
        ..Default::default()
    };
    c.cancel_operation(req)
        .await
        .map(|r| {
            r.into_owned()
                .operation
                .as_option()
                .cloned()
                .unwrap_or_default()
        })
        .map_err(rpc_err)
}

/// Follows one operation until it ends (Ctrl-C stops following, not the
/// operation); a dropped stream is opened again.
async fn watch(client: &ApiClient, id: &str) {
    if let Some(o) = follow(client, id, watch_line).await
        && state(&o) != "done"
    {
        crate::tenancy::set_failed();
    }
}

/// Prints `line` of operation `id` each time it changes, over
/// `WatchOperation` (opened again when the stream drops), until the
/// operation ends; answers the ended operation. `None` when it can't be
/// followed (the error printed) or Ctrl-C stopped following, which leaves
/// the operation running.
pub(crate) async fn follow(
    client: &ApiClient,
    id: &str,
    line: impl Fn(&Operation) -> String,
) -> Option<Operation> {
    let c = match rpc(client).await {
        Ok(c) => c,
        Err(e) => {
            err(e);
            return None;
        }
    };
    let req = WatchOperationRequest {
        id: id.into(),
        ..Default::default()
    };
    let mut last = String::new();
    let follow = async {
        loop {
            let mut stream = match c.watch_operation(req.clone()).await {
                Ok(s) => s,
                Err(e) => {
                    err(rpc_err(e));
                    return None;
                }
            };
            loop {
                let o = match stream.message().await {
                    Ok(Some(m)) => m.to_owned_message().operation.as_option().cloned(),
                    Ok(None) | Err(_) => break,
                };
                let Some(o) = o else { continue };
                let l = line(&o);
                if l != last {
                    println!("{l}");
                    last = l;
                }
                if state(&o) != "running" {
                    return Some(o);
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        o = follow => o,
        _ = tokio::signal::ctrl_c() => {
            println!("Stopped following; the operation goes on.");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Operation {
        Operation {
            id: "0123456789abcdef".into(),
            kind: "migrate".into(),
            target: "vm web-1".into(),
            state: OperationState::OPERATION_STATE_RUNNING.into(),
            phase: "copying".into(),
            done: 3,
            total: 10,
            unit: "GiB".into(),
            message: "copying memory".into(),
            attempts: 1,
            last_error: "target busy".into(),
            started_unix: 1_800_000_000,
            created_by: "api:u1".into(),
            deadline_unix: 1_800_003_600,
            ..Default::default()
        }
    }

    #[test]
    fn a_row_and_the_details_say_how_it_goes() {
        colored::control::set_override(false);
        let o = sample();
        let r = Row::from(&o);
        assert_eq!(
            (r.state.as_str(), r.progress.as_str(), r.target.as_str()),
            ("running", "3/10 GiB", "vm web-1")
        );
        let l = lines(&o);
        assert_eq!(l[0], "Operation: 0123456789abcdef");
        assert_eq!(l[3], "State:     running");
        assert_eq!(l[4], "Phase:     copying");
        assert_eq!(l[5], "Progress:  3/10 GiB");
        assert!(l.contains(&"Retries:   1 failed tries, the last: target busy".to_string()));
        assert!(
            l.iter()
                .any(|x| x.starts_with("Started:") && x.ends_with("by api:u1"))
        );
        assert!(l.iter().any(|x| x.starts_with("Deadline:")));
        assert!(
            !l.iter()
                .any(|x| x.starts_with("Finished:") || x.starts_with("Cancel:"))
        );
        assert_eq!(
            watch_line(&o),
            "running  3/10 GiB  copying memory  (retrying: target busy)"
        );
    }

    #[test]
    fn an_evacuation_lists_its_vms_and_their_migrations() {
        assert!(child_lines(&[]).is_empty());
        let children = [
            OperationChild {
                vm: "id-web".into(),
                name: "web".into(),
                operation: Some("1111222233334444".into()),
                outcome: "moved".into(),
                ..Default::default()
            },
            OperationChild {
                vm: "id-db".into(),
                name: "db".into(),
                outcome: "left".into(),
                reason: "it can't migrate: disk db-root is on datastore local".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            child_lines(&children),
            [
                "VMs:",
                "  web: moved; operation 1111222233334444",
                "  db: left (it can't migrate: disk db-root is on datastore local)",
            ]
        );
    }

    #[test]
    fn a_cancel_asked_shows_until_it_has_ended() {
        let mut o = sample();
        o.cancel_requested_by = Some("api:u2".into());
        o.cancel_requested_unix = 1_800_000_100;
        assert_eq!(Row::from(&o).state, "cancelling");
        assert!(
            lines(&o)
                .iter()
                .any(|l| l.starts_with("Cancel:    asked by api:u2 at "))
        );
        o.state = OperationState::OPERATION_STATE_CANCELLED.into();
        o.finished_unix = 1_800_000_101;
        o.message = "cancelled; stopped after step 3 of 10".into();
        assert_eq!(Row::from(&o).state, "cancelled");
        assert_eq!(
            watch_line(&o),
            "cancelled  3/10 GiB  cancelled; stopped after step 3 of 10"
        );
        let mut fresh = Operation {
            unit: "steps".into(),
            ..Default::default()
        };
        assert_eq!(progress(&fresh), "-");
        fresh.total = 2;
        assert_eq!(progress(&fresh), "0/2 steps");
    }

    #[test]
    fn a_cancel_says_whether_it_ended_the_operation() {
        colored::control::set_override(false);
        let mut o = sample();
        assert!(cancel_line(&o, true).starts_with("OK: cancel asked;"));
        // An image pull's cancel ends it at once (D29): this call did it.
        o.state = OperationState::OPERATION_STATE_CANCELLED.into();
        assert_eq!(
            cancel_line(&o, true),
            "Cancelled: operation 0123456789abcdef"
        );
        // It had ended before the call.
        assert_eq!(
            cancel_line(&o, false),
            "Operation 0123456789abcdef has already ended: cancelled"
        );
        o.state = OperationState::OPERATION_STATE_DONE.into();
        assert_eq!(
            cancel_line(&o, true),
            "Operation 0123456789abcdef has already ended: done"
        );
    }

    #[test]
    fn states_are_words() {
        assert_eq!(
            state_of("Cancelled"),
            Some(OperationState::OPERATION_STATE_CANCELLED)
        );
        assert_eq!(state_of("nope"), None);
    }
}
