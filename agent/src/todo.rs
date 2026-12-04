//! Durable root todo list. State lives only in transcript messages: every successful mutating
//! `todo` result carries `provider_data.todo`, as do compaction summaries and backend-inserted
//! user edits. Each call is one atomic op addressed by exact task content / phase name.
use serde_json::{Map, Value, json};
use starkbot_core::{
    Message, TodoPhase, TodoStatus, TodoTask, ToolCall, ToolDefinition, ToolResult,
};
use std::collections::BTreeSet;

const MAX_PHASES: usize = 20;
const MAX_TASKS: usize = 100;
const MAX_CONTENT: usize = 1000;
const MAX_PHASE: usize = 120;
const MAX_REASON: usize = 500;
const DEFAULT_PHASE: &str = "Tasks";

pub(crate) fn definition() -> ToolDefinition {
    let item = json!({"type":"string","minLength":1,"maxLength":MAX_CONTENT});
    let items = json!({"type":"array","minItems":1,"maxItems":MAX_TASKS,"items":item});
    ToolDefinition {
        name: "todo".into(),
        description: "Track multi-step work as phases of tasks; the user sees this list live. Call `init` before any work with three or more steps (or when the user gives several tasks), then keep it current: `start` the task you work on (exactly one task is in progress; starting another returns the previous one to pending), mark it `done` immediately after finishing it instead of batching, `append` newly discovered work, `drop` tasks that became unnecessary, and `block` a task with a reason when it cannot proceed instead of stalling. Ops: init{list:[{phase,items}]} or init{items,phase?} replaces the list; start{task}; done{task|phase|none=all open}; drop{task|phase|none=all open}; block{task|phase,reason?}; unblock{task|phase}; rm{task|phase|none=clear}; append{phase,items}; view. Tasks are addressed by exact content; contents and phase names are unique. Each call is atomic: on error nothing changes. Limits: 20 phases, 100 tasks, 1000 characters per task, 120 per phase name, 500 per single-line reason. Before finishing, close every task (done/drop) or block it with a reason.".into(),
        parameters: json!({"type":"object","additionalProperties":false,"properties":{
            "op":{"type":"string","enum":["init","start","done","drop","block","unblock","rm","append","view"]},
            "list":{"type":"array","minItems":1,"maxItems":MAX_PHASES,"items":{"type":"object","additionalProperties":false,"properties":{"phase":{"type":"string","minLength":1,"maxLength":MAX_PHASE},"items":items},"required":["phase","items"]}},
            "items":items,
            "phase":{"type":"string","minLength":1,"maxLength":MAX_PHASE},
            "task":{"type":"string","minLength":1,"maxLength":MAX_CONTENT},
            "reason":{"type":"string","maxLength":MAX_REASON}
        },"required":["op"]}),
    }
}

/// Validate caps and uniqueness, trim text, then keep exactly one active task where possible:
/// the first `in_progress` survives (later ones return to pending); with none, the first
/// `pending` task is promoted. Blocked tasks are never promoted.
pub fn normalize_phases(phases: Vec<TodoPhase>) -> Result<Vec<TodoPhase>, String> {
    if phases.len() > MAX_PHASES {
        return Err(format!("todo accepts at most {MAX_PHASES} phases"));
    }
    let mut names = BTreeSet::new();
    let mut contents = BTreeSet::new();
    let mut out = Vec::with_capacity(phases.len());
    for phase in phases {
        let name = phase_name(&phase.name)?;
        if !names.insert(name.clone()) {
            return Err(format!("Duplicate phase name: {name}"));
        }
        let mut tasks = Vec::with_capacity(phase.tasks.len());
        for task in phase.tasks {
            let content = task_content(&task.content)?;
            if !contents.insert(content.clone()) {
                return Err(format!("Duplicate task: {content}"));
            }
            let blocker = match (task.status, task.blocker) {
                (TodoStatus::Blocked, Some(reason)) => reason_text(&reason)?,
                (TodoStatus::Blocked, None) => None,
                (_, Some(_)) => {
                    return Err(format!("Only blocked tasks can carry a blocker: {content}"));
                }
                (_, None) => None,
            };
            tasks.push(TodoTask {
                content,
                status: task.status,
                blocker,
            });
        }
        out.push(TodoPhase { name, tasks });
    }
    if contents.len() > MAX_TASKS {
        return Err(format!("todo accepts at most {MAX_TASKS} tasks"));
    }
    let mut active = false;
    for task in out.iter_mut().flat_map(|p| p.tasks.iter_mut()) {
        if task.status == TodoStatus::InProgress {
            if active {
                task.status = TodoStatus::Pending;
            }
            active = true;
        }
    }
    if !active
        && let Some(task) = out
            .iter_mut()
            .flat_map(|p| p.tasks.iter_mut())
            .find(|t| t.status == TodoStatus::Pending)
    {
        task.status = TodoStatus::InProgress;
    }
    Ok(out)
}

fn phase_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_PHASE {
        return Err(format!("Phase names must contain 1–{MAX_PHASE} characters"));
    }
    Ok(name.to_owned())
}
fn task_content(raw: &str) -> Result<String, String> {
    let content = raw.trim();
    if content.is_empty() || content.chars().count() > MAX_CONTENT {
        return Err(format!(
            "Task contents must contain 1–{MAX_CONTENT} characters"
        ));
    }
    Ok(content.to_owned())
}
fn reason_text(raw: &str) -> Result<Option<String>, String> {
    let reason = raw.trim();
    if reason.chars().count() > MAX_REASON || reason.contains(['\n', '\r']) {
        return Err(format!(
            "Block reasons must be one line of at most {MAX_REASON} characters"
        ));
    }
    Ok((!reason.is_empty()).then(|| reason.to_owned()))
}

/// Newest todo state in the transcript; empty when none was ever written.
pub(crate) fn latest_todo(messages: &[Message]) -> Vec<TodoPhase> {
    messages
        .iter()
        .rev()
        .filter(|m| !(m.role == "tool" && m.is_error))
        .filter_map(|m| m.provider_data.as_ref()?.get("todo"))
        .find_map(|v| serde_json::from_value::<Vec<TodoPhase>>(v.clone()).ok())
        .unwrap_or_default()
}

pub(crate) fn is_open(status: TodoStatus) -> bool {
    matches!(status, TodoStatus::Pending | TodoStatus::InProgress)
}

/// Indented phase tree used in compaction summaries and the completion reminder.
pub(crate) fn render(phases: &[TodoPhase]) -> String {
    let mut out = String::new();
    for phase in phases {
        let done = phase
            .tasks
            .iter()
            .filter(|t| t.status == TodoStatus::Completed)
            .count();
        out.push_str(&format!("{} ({done}/{})\n", phase.name, phase.tasks.len()));
        for task in &phase.tasks {
            let mark = match task.status {
                TodoStatus::Pending => "[ ]",
                TodoStatus::InProgress => "[>]",
                TodoStatus::Completed => "[x]",
                TodoStatus::Abandoned => "[-]",
                TodoStatus::Blocked => "[!]",
            };
            out.push_str(&format!("  {mark} {}", task.content));
            match (&task.status, &task.blocker) {
                (TodoStatus::Blocked, Some(reason)) => {
                    out.push_str(&format!(" (blocked: {reason})"))
                }
                (TodoStatus::Abandoned, _) => out.push_str(" (dropped)"),
                _ => {}
            }
            out.push('\n');
        }
    }
    out
}

fn summary(phases: &[TodoPhase]) -> String {
    let tasks: Vec<_> = phases.iter().flat_map(|p| &p.tasks).collect();
    if tasks.is_empty() {
        return "Todo list is empty".into();
    }
    let done = tasks
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    let blocked = tasks
        .iter()
        .filter(|t| t.status == TodoStatus::Blocked)
        .count();
    let mut text = format!("{done}/{} done", tasks.len());
    if let Some(task) = tasks.iter().find(|t| t.status == TodoStatus::InProgress) {
        text.push_str(&format!("; in progress: {}", task.content));
    } else if tasks
        .iter()
        .all(|t| !is_open(t.status) && t.status != TodoStatus::Blocked)
    {
        text.push_str("; all tasks closed");
    }
    if blocked > 0 {
        text.push_str(&format!("; {blocked} blocked"));
    }
    text
}

/// Execute one `todo` call. Returns the result and, for successful mutations, the new state
/// to persist as `provider_data.todo` on the result message.
pub(crate) fn execute(
    call: &ToolCall,
    messages: &[Message],
) -> (ToolResult, Option<Vec<TodoPhase>>) {
    let Some(args) = call.arguments.as_object() else {
        return (ToolResult::error("todo expects an object with an op"), None);
    };
    let Some(op) = args.get("op").and_then(Value::as_str) else {
        return (ToolResult::error("todo requires an op"), None);
    };
    let current = latest_todo(messages);
    if op == "view" {
        return match allowed(args, &[]) {
            Ok(()) => (
                ToolResult::success(json!({"op":op,"phases":current,"summary":summary(&current)})),
                None,
            ),
            Err(error) => (ToolResult::error(error), None),
        };
    }
    match apply(op, args, current).and_then(normalize_phases) {
        Ok(phases) => (
            ToolResult::success(json!({"op":op,"phases":phases,"summary":summary(&phases)})),
            Some(phases),
        ),
        Err(error) => (ToolResult::error(error), None),
    }
}

fn allowed(args: &Map<String, Value>, fields: &[&str]) -> Result<(), String> {
    match args
        .keys()
        .find(|k| *k != "op" && !fields.contains(&k.as_str()))
    {
        Some(key) => Err(format!("todo op does not accept `{key}`")),
        None => Ok(()),
    }
}
fn string<'a>(args: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>, String> {
    match args.get(field) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{field}` must be a string")),
    }
}
fn strings(value: Option<&Value>, field: &str) -> Result<Vec<String>, String> {
    let items = value
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| format!("`{field}` must be a nonempty array of strings"))?;
    items
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("`{field}` must contain only strings"))
        })
        .collect()
}
fn pending(contents: Vec<String>) -> Vec<TodoTask> {
    contents
        .into_iter()
        .map(|content| TodoTask {
            content,
            status: TodoStatus::Pending,
            blocker: None,
        })
        .collect()
}

enum Target<'a> {
    Task(&'a str),
    Phase(&'a str),
    All,
}
fn target<'a>(args: &'a Map<String, Value>, required: bool) -> Result<Target<'a>, String> {
    match (string(args, "task")?, string(args, "phase")?) {
        (Some(_), Some(_)) => Err("Give either task or phase, not both".into()),
        (Some(task), None) => Ok(Target::Task(task)),
        (None, Some(phase)) => Ok(Target::Phase(phase)),
        (None, None) if required => Err("This op requires a task or phase".into()),
        (None, None) => Ok(Target::All),
    }
}
fn find_task<'a>(phases: &'a mut [TodoPhase], content: &str) -> Result<&'a mut TodoTask, String> {
    let content = content.trim();
    phases
        .iter_mut()
        .flat_map(|p| p.tasks.iter_mut())
        .find(|t| t.content == content)
        .ok_or_else(|| format!("No task with exact content: {content}"))
}
fn find_phase<'a>(phases: &'a mut [TodoPhase], name: &str) -> Result<&'a mut TodoPhase, String> {
    let name = name.trim();
    phases
        .iter_mut()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("No phase named: {name}"))
}
/// Tasks selected by a target; `open_only` limits phase/all selections to unfinished tasks.
fn selected<'a>(
    phases: &'a mut [TodoPhase],
    target: &Target<'_>,
    open_only: bool,
) -> Result<Vec<&'a mut TodoTask>, String> {
    let tasks: Vec<&mut TodoTask> = match target {
        Target::Task(content) => return Ok(vec![find_task(phases, content)?]),
        Target::Phase(name) => find_phase(phases, name)?.tasks.iter_mut().collect(),
        Target::All => phases.iter_mut().flat_map(|p| p.tasks.iter_mut()).collect(),
    };
    Ok(tasks
        .into_iter()
        .filter(|t| !open_only || is_open(t.status) || t.status == TodoStatus::Blocked)
        .collect())
}

fn apply(
    op: &str,
    args: &Map<String, Value>,
    mut phases: Vec<TodoPhase>,
) -> Result<Vec<TodoPhase>, String> {
    match op {
        "init" => {
            allowed(args, &["list", "items", "phase"])?;
            match (args.get("list"), args.get("items")) {
                (Some(_), Some(_)) => Err("init takes either list or items, not both".into()),
                (Some(list), None) => {
                    if args.contains_key("phase") {
                        return Err("init with list names phases inside the list".into());
                    }
                    let list = list
                        .as_array()
                        .filter(|l| !l.is_empty())
                        .ok_or("`list` must be a nonempty array")?;
                    list.iter()
                        .map(|entry| {
                            let entry =
                                entry.as_object().ok_or("`list` entries must be objects")?;
                            allowed(entry, &["phase", "items"]).map_err(|_| {
                                "`list` entries take only phase and items".to_owned()
                            })?;
                            let name =
                                string(entry, "phase")?.ok_or("Each list entry needs a phase")?;
                            Ok(TodoPhase {
                                name: name.to_owned(),
                                tasks: pending(strings(entry.get("items"), "items")?),
                            })
                        })
                        .collect()
                }
                (None, Some(items)) => Ok(vec![TodoPhase {
                    name: string(args, "phase")?.unwrap_or(DEFAULT_PHASE).to_owned(),
                    tasks: pending(strings(Some(items), "items")?),
                }]),
                (None, None) => Err("init requires list or items".into()),
            }
        }
        "start" => {
            allowed(args, &["task"])?;
            let content = string(args, "task")?.ok_or("start requires a task")?;
            find_task(&mut phases, content)?;
            for task in phases.iter_mut().flat_map(|p| p.tasks.iter_mut()) {
                if task.status == TodoStatus::InProgress {
                    task.status = TodoStatus::Pending;
                }
            }
            let task = find_task(&mut phases, content)?;
            task.status = TodoStatus::InProgress;
            task.blocker = None;
            Ok(phases)
        }
        "done" | "drop" => {
            allowed(args, &["task", "phase"])?;
            let status = if op == "done" {
                TodoStatus::Completed
            } else {
                TodoStatus::Abandoned
            };
            let target = target(args, false)?;
            let tasks = selected(&mut phases, &target, true)?;
            if tasks.is_empty() {
                return Err("No open tasks to close".into());
            }
            for task in tasks {
                task.status = status;
                task.blocker = None;
            }
            Ok(phases)
        }
        "block" => {
            allowed(args, &["task", "phase", "reason"])?;
            let reason = string(args, "reason")?
                .map(reason_text)
                .transpose()?
                .flatten();
            let target = target(args, true)?;
            let tasks: Vec<_> = selected(&mut phases, &target, true)?
                .into_iter()
                .filter(|t| t.status != TodoStatus::Blocked || matches!(target, Target::Task(_)))
                .collect();
            if tasks.is_empty() {
                return Err("No open tasks to block".into());
            }
            for task in tasks {
                if !(is_open(task.status) || task.status == TodoStatus::Blocked) {
                    return Err(format!("Task is already closed: {}", task.content));
                }
                task.status = TodoStatus::Blocked;
                task.blocker.clone_from(&reason);
            }
            Ok(phases)
        }
        "unblock" => {
            allowed(args, &["task", "phase"])?;
            let target = target(args, true)?;
            let tasks: Vec<_> = selected(&mut phases, &target, false)?
                .into_iter()
                .filter(|t| t.status == TodoStatus::Blocked)
                .collect();
            if tasks.is_empty() {
                return Err("No blocked tasks to unblock".into());
            }
            for task in tasks {
                task.status = TodoStatus::Pending;
                task.blocker = None;
            }
            Ok(phases)
        }
        "rm" => {
            allowed(args, &["task", "phase"])?;
            match target(args, false)? {
                Target::Task(content) => {
                    find_task(&mut phases, content)?;
                    let content = content.trim();
                    for phase in &mut phases {
                        phase.tasks.retain(|t| t.content != content);
                    }
                    phases.retain(|p| !p.tasks.is_empty());
                }
                Target::Phase(name) => {
                    find_phase(&mut phases, name)?;
                    phases.retain(|p| p.name != name.trim());
                }
                Target::All => phases.clear(),
            }
            Ok(phases)
        }
        "append" => {
            allowed(args, &["phase", "items"])?;
            let name = phase_name(string(args, "phase")?.ok_or("append requires a phase")?)?;
            let items = strings(args.get("items"), "items")?;
            for item in &items {
                let item = item.trim();
                if phases
                    .iter()
                    .flat_map(|p| &p.tasks)
                    .any(|t| t.content == item)
                {
                    return Err(format!("Task already exists: {item}"));
                }
            }
            match phases.iter_mut().find(|p| p.name == name) {
                Some(phase) => phase.tasks.extend(pending(items)),
                None => phases.push(TodoPhase {
                    name,
                    tasks: pending(items),
                }),
            }
            Ok(phases)
        }
        _ => Err(format!("Unknown todo op: {op}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: Value) -> ToolCall {
        ToolCall {
            id: "t".into(),
            name: "todo".into(),
            arguments: args,
        }
    }
    fn state(phases: &[TodoPhase]) -> Vec<Message> {
        let mut message = Message::text("tool", "{}");
        message.tool_call_id = Some("prior".into());
        message.provider_data = Some(json!({"todo":phases}));
        vec![message]
    }
    fn run(phases: &[TodoPhase], args: Value) -> Result<Vec<TodoPhase>, String> {
        let (result, saved) = execute(&call(args), &state(phases));
        if result.is_error {
            assert!(saved.is_none());
            return Err(result.content["error"].as_str().unwrap().to_owned());
        }
        let phases = saved.unwrap();
        assert_eq!(result.content["phases"], json!(phases));
        Ok(phases)
    }
    fn statuses(phases: &[TodoPhase]) -> Vec<(String, TodoStatus)> {
        phases
            .iter()
            .flat_map(|p| &p.tasks)
            .map(|t| (t.content.clone(), t.status))
            .collect()
    }
    fn base() -> Vec<TodoPhase> {
        run(&[], json!({"op":"init","list":[{"phase":"Explore","items":["a","b"]},{"phase":"Build","items":["c","d"]}]})).unwrap()
    }
    use TodoStatus::*;

    #[test]
    fn init_replaces_and_promotes_first_task() {
        assert_eq!(
            statuses(&base()),
            vec![
                ("a".into(), InProgress),
                ("b".into(), Pending),
                ("c".into(), Pending),
                ("d".into(), Pending)
            ]
        );
        let single = run(&base(), json!({"op":"init","items":[" x "]})).unwrap();
        assert_eq!(
            single,
            vec![TodoPhase {
                name: "Tasks".into(),
                tasks: vec![TodoTask {
                    content: "x".into(),
                    status: InProgress,
                    blocker: None
                }]
            }]
        );
        let named = run(&[], json!({"op":"init","items":["x"],"phase":"P"})).unwrap();
        assert_eq!(named[0].name, "P");
    }

    #[test]
    fn start_done_drop_transitions() {
        let started = run(&base(), json!({"op":"start","task":"c"})).unwrap();
        assert_eq!(statuses(&started)[0].1, Pending);
        assert_eq!(statuses(&started)[2].1, InProgress);
        let done = run(&started, json!({"op":"done","task":"c"})).unwrap();
        // Completing the active task auto-promotes the first pending one.
        assert_eq!(
            statuses(&done),
            vec![
                ("a".into(), InProgress),
                ("b".into(), Pending),
                ("c".into(), Completed),
                ("d".into(), Pending)
            ]
        );
        let phase_done = run(&done, json!({"op":"done","phase":"Explore"})).unwrap();
        assert_eq!(
            statuses(&phase_done),
            vec![
                ("a".into(), Completed),
                ("b".into(), Completed),
                ("c".into(), Completed),
                ("d".into(), InProgress)
            ]
        );
        let dropped = run(&phase_done, json!({"op":"drop"})).unwrap();
        assert_eq!(statuses(&dropped)[3].1, Abandoned);
        assert_eq!(
            statuses(&dropped)[0].1,
            Completed,
            "closed tasks keep their status"
        );
        assert!(
            run(&dropped, json!({"op":"done"}))
                .unwrap_err()
                .contains("No open tasks")
        );
    }

    #[test]
    fn block_unblock_and_blocked_is_never_promoted() {
        let blocked = run(
            &base(),
            json!({"op":"block","task":"a","reason":"needs creds"}),
        )
        .unwrap();
        assert_eq!(statuses(&blocked)[0].1, Blocked);
        assert_eq!(blocked[0].tasks[0].blocker.as_deref(), Some("needs creds"));
        assert_eq!(
            statuses(&blocked)[1].1,
            InProgress,
            "first pending promoted, blocked skipped"
        );
        let phase = run(&blocked, json!({"op":"block","phase":"Explore"})).unwrap();
        assert_eq!(statuses(&phase)[1].1, Blocked);
        assert_eq!(
            phase[0].tasks[0].blocker.as_deref(),
            Some("needs creds"),
            "already blocked tasks keep reasons"
        );
        assert_eq!(statuses(&phase)[2].1, InProgress);
        let unblocked = run(&phase, json!({"op":"unblock","phase":"Explore"})).unwrap();
        assert_eq!(
            statuses(&unblocked)[..2],
            [("a".into(), Pending), ("b".into(), Pending)]
        );
        assert_eq!(unblocked[0].tasks[0].blocker, None);
        assert!(run(&unblocked, json!({"op":"unblock","task":"a"})).is_err());
        assert!(
            run(
                &base(),
                json!({"op":"block","task":"a","reason":"two\nlines"})
            )
            .is_err()
        );
        assert!(run(&base(), json!({"op":"block"})).is_err());
        let only_blocked = run(&[], json!({"op":"init","items":["x"]})).unwrap();
        let only_blocked = run(&only_blocked, json!({"op":"block","task":"x"})).unwrap();
        assert_eq!(statuses(&only_blocked), vec![("x".into(), Blocked)]);
    }

    #[test]
    fn rm_append_and_view() {
        let removed = run(&base(), json!({"op":"rm","task":"a"})).unwrap();
        assert_eq!(statuses(&removed)[0], ("b".into(), InProgress));
        let removed = run(&removed, json!({"op":"rm","task":"b"})).unwrap();
        assert_eq!(removed.len(), 1, "emptied phase is removed");
        assert!(
            run(&base(), json!({"op":"rm","phase":"Build"}))
                .unwrap()
                .iter()
                .all(|p| p.name != "Build")
        );
        assert!(run(&base(), json!({"op":"rm"})).unwrap().is_empty());
        let appended = run(
            &base(),
            json!({"op":"append","phase":"Build","items":["e"]}),
        )
        .unwrap();
        assert_eq!(appended[1].tasks.last().unwrap().content, "e");
        let appended = run(
            &appended,
            json!({"op":"append","phase":"Verify","items":["f"]}),
        )
        .unwrap();
        assert_eq!(appended[2].name, "Verify");
        let (view, saved) = execute(&call(json!({"op":"view"})), &state(&base()));
        assert!(!view.is_error && saved.is_none());
        assert_eq!(view.content["phases"], json!(base()));
        assert_eq!(view.content["summary"], "0/4 done; in progress: a");
    }

    #[test]
    fn errors_are_atomic_and_reject_duplicates_and_bad_fields() {
        let before = base();
        for args in [
            json!({"op":"append","phase":"Build","items":["e","a"]}),
            json!({"op":"init","items":["x","x"]}),
            json!({"op":"init","list":[{"phase":"P","items":["x"]},{"phase":"P","items":["y"]}]}),
            json!({"op":"start","task":"missing"}),
            json!({"op":"done","task":"a","phase":"Explore"}),
            json!({"op":"done","task":"a","reason":"no"}),
            json!({"op":"init","items":["x"],"list":[]}),
            json!({"op":"bogus"}),
            json!({}),
        ] {
            let (result, saved) = execute(&call(args.clone()), &state(&before));
            assert!(result.is_error && saved.is_none(), "{args}");
        }
        // A failing multi-step op never yields partial state; the latest state is still `before`.
        assert_eq!(latest_todo(&state(&before)), before);
    }

    #[test]
    fn caps_are_enforced() {
        let many: Vec<String> = (0..101).map(|i| i.to_string()).collect();
        assert!(
            run(&[], json!({"op":"init","items":many}))
                .unwrap_err()
                .contains("100")
        );
        let phases: Vec<Value> = (0..21)
            .map(|i| json!({"phase":format!("p{i}"),"items":[format!("t{i}")]}))
            .collect();
        assert!(
            run(&[], json!({"op":"init","list":phases}))
                .unwrap_err()
                .contains("20")
        );
        assert!(run(&[], json!({"op":"init","items":["x".repeat(1001)]})).is_err());
        assert!(run(&[], json!({"op":"init","items":["é".repeat(1000)]})).is_ok());
        assert!(
            run(
                &[],
                json!({"op":"init","items":["x"],"phase":"p".repeat(121)})
            )
            .is_err()
        );
        assert!(
            run(
                &base(),
                json!({"op":"block","task":"a","reason":"r".repeat(501)})
            )
            .is_err()
        );
        let full: Vec<String> = (0..100).map(|i| i.to_string()).collect();
        let full = run(&[], json!({"op":"init","items":full})).unwrap();
        assert!(
            run(
                &full,
                json!({"op":"append","phase":"Tasks","items":["new"]})
            )
            .is_err()
        );
    }

    #[test]
    fn normalize_phases_keeps_first_active_and_validates() {
        let task = |content: &str, status| TodoTask {
            content: content.into(),
            status,
            blocker: None,
        };
        let phases = normalize_phases(vec![TodoPhase {
            name: "P".into(),
            tasks: vec![
                task("a", Blocked),
                task("b", InProgress),
                task("c", InProgress),
            ],
        }])
        .unwrap();
        assert_eq!(
            statuses(&phases),
            vec![
                ("a".into(), Blocked),
                ("b".into(), InProgress),
                ("c".into(), Pending)
            ]
        );
        let mut bad = task("a", Pending);
        bad.blocker = Some("x".into());
        assert!(
            normalize_phases(vec![TodoPhase {
                name: "P".into(),
                tasks: vec![bad]
            }])
            .is_err()
        );
        assert!(
            normalize_phases(vec![TodoPhase {
                name: " ".into(),
                tasks: vec![]
            }])
            .is_err()
        );
        assert!(
            normalize_phases(vec![
                TodoPhase {
                    name: "P".into(),
                    tasks: vec![task("a", Pending)]
                },
                TodoPhase {
                    name: "Q".into(),
                    tasks: vec![task("a", Pending)]
                }
            ])
            .is_err()
        );
        assert_eq!(normalize_phases(vec![]).unwrap(), vec![]);
    }

    #[test]
    fn latest_todo_reads_newest_provider_data_and_skips_errors() {
        let first = base();
        let mut edited = first.clone();
        edited[0].name = "Edited".into();
        let mut user_edit = Message::text(
            "user",
            "<system-reminder>The user edited the todo list</system-reminder>",
        );
        user_edit.provider_data = Some(json!({"todo":edited}));
        let mut error = Message::text("tool", "{}");
        error.tool_call_id = Some("e".into());
        error.is_error = true;
        error.provider_data = Some(json!({"todo":[]}));
        let mut messages = state(&first);
        messages.push(user_edit);
        messages.push(error);
        messages.push(Message::text("assistant", "no todo here"));
        assert_eq!(latest_todo(&messages), edited);
        assert!(latest_todo(&[Message::text("user", "hi")]).is_empty());
    }

    #[test]
    fn render_shows_phase_tree() {
        let blocked = run(&base(), json!({"op":"block","task":"b","reason":"waiting"})).unwrap();
        let done = run(&blocked, json!({"op":"done","task":"a"})).unwrap();
        assert_eq!(
            render(&done),
            "Explore (1/2)\n  [x] a\n  [!] b (blocked: waiting)\nBuild (0/2)\n  [>] c\n  [ ] d\n"
        );
    }
}
