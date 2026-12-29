//! The full agent loop over real fixture repositories with a scripted model:
//! prompt -> search -> file selection -> edit -> test -> failure recovery ->
//! passing test -> summary.

use kara_agent::approver::{ApproveOrdinary, DenyAll};
use kara_agent::AgentSettings;
use kara_core::permissions::Mode;
use kara_inference::scripted::{call, text, ScriptedProvider, FAILS};
use kara_inference::{ChatRequest, ChatResponse, Role};
use kara_integration_tests::*;
use kara_protocol::{AgentEvent, AgentMode, TurnOutcome};
use serde_json::json;
use std::sync::Arc;

fn last_tool_result(req: &ChatRequest) -> String {
    req.messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Tool)
        .map(|m| m.content.clone())
        .unwrap_or_default()
}

#[tokio::test]
async fn fixes_bug_with_failure_recovery() {
    if !have(python(), "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let script = vec![
        call("update_plan", json!({"steps": [{"title": "find discount code", "status": "in_progress"}, {"title": "fix and test"}], "hypothesis": "discount math is wrong"})),
        call("grep", json!({"pattern": "def apply_discount"})),
        call("read_file", json!({"path": "shop/cart.py"})),
        // First attempt is wrong on purpose (still discounts incorrectly).
        call("edit_file", json!({"path": "shop/cart.py", "old_string": "return round(self.total() * percent / 100)", "new_string": "return round(self.total() - percent)"})),
        call("run_test", json!({"files": ["test/test_cart.py"]})),
        // Recover: correct fix.
        call("edit_file", json!({"path": "shop/cart.py", "old_string": "return round(self.total() - percent)", "new_string": "return round(self.total() * (100 - percent) / 100)"})),
        call("run_test", json!({"files": ["test/test_cart.py"]})),
        call("git_diff", json!({})),
        text("Fixed `Cart.apply_discount` in shop/cart.py: it returned the discount amount instead of the discounted total. test/test_cart.py passes."),
    ];
    let provider = Arc::new(ScriptedProvider::new(script));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn(
            "The cart discount tests are failing. Find the bug and fix it.",
            AgentMode::Execute,
        )
        .await;

    assert_eq!(r.outcome, TurnOutcome::Completed, "{}", r.summary);
    assert_eq!(r.changed_files, vec!["shop/cart.py"]);
    assert_eq!(r.stats.tests_run, 2);
    assert!(r.last_test.as_ref().unwrap().succeeded());
    assert_eq!(
        h.agent.state.retries, 1,
        "one failed verification before recovery"
    );
    assert_eq!(r.stats.invalid_tool_calls, 0);

    // The real check passes in the repository.
    let (ok, out) = repo.run("python3 -m unittest test.test_cart");
    assert!(ok || cfg!(windows), "{out}");

    // The failing run was reported to the model with failure details.
    let reqs = requests.lock().unwrap();
    let after_first_test = last_tool_result(&reqs[5]);
    assert!(after_first_test.contains("FAILED"), "{after_first_test}");
    assert!(
        after_first_test.contains("Working memory"),
        "working memory is attached"
    );
    assert!(
        after_first_test.contains("discount math is wrong"),
        "hypothesis is in working memory"
    );

    // Orientation pointed at the right file without dumping the repo.
    let first_user = &reqs[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap()
        .content;
    assert!(first_user.contains("shop/cart.py"), "{first_user}");
    assert!(
        !first_user.contains("def total(self)"),
        "file contents are not dumped into context"
    );

    let events = h.events();
    let tests: Vec<bool> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TestFinished { report } => Some(report.succeeded()),
            _ => None,
        })
        .collect();
    assert_eq!(tests, vec![false, true]);
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::FileChanged { .. })));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnFinished {
            outcome: TurnOutcome::Completed,
            ..
        })
    ));
}

#[tokio::test]
async fn verification_gate_requires_tests_after_edits() {
    if !have(python(), "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|req: &ChatRequest, n| match n {
        0 => call("read_file", json!({"path": "shop/report.py"})),
        1 => call(
            "edit_file",
            json!({"path": "shop/report.py", "old_string": "from shop.format import money", "new_string": "from shop.format import format_money as money"}),
        ),
        // Tries to finish without testing.
        2 => text("Done."),
        _ => {
            let last = req.messages.last().unwrap();
            if last.role == Role::User && last.content.contains("have not run tests") {
                call("run_test", json!({"files": ["test/test_report.py"]}))
            } else {
                text("Fixed the import in shop/report.py; test_report passes.")
            }
        }
    }));
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn(
            "test_report fails with an import error. Fix it.",
            AgentMode::Execute,
        )
        .await;
    assert_eq!(r.outcome, TurnOutcome::Completed);
    assert_eq!(r.stats.tests_run, 1, "the gate forced a test run");
    assert!(r.last_test.unwrap().succeeded());
}

#[tokio::test]
async fn recovery_is_bounded_and_reported() {
    if !have(python(), "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| {
        if n == 0 {
            call(
                "edit_file",
                json!({"path": "shop/cart.py", "old_string": "percent / 100)", "new_string": "percent / 100) + 0"}),
            )
        } else {
            // Keeps running the failing tests without fixing anything.
            call(
                "run_test",
                json!({"files": ["test/test_cart.py"], "timeout_secs": 60 + n}),
            )
        }
    }));
    let settings = AgentSettings {
        max_recovery_attempts: 2,
        ..Default::default()
    };
    let mut h = Harness::with_settings(
        &repo,
        provider,
        Mode::Workspace,
        Arc::new(DenyAll),
        settings,
    );
    let r = h
        .agent
        .run_turn("fix the discount", AgentMode::Execute)
        .await;
    assert_eq!(r.outcome, TurnOutcome::Stalled);
    assert!(r.summary.contains("max_recovery_attempts"), "{}", r.summary);
    assert_eq!(r.stats.tests_run, 3);
}

#[tokio::test]
async fn repeated_identical_calls_stall_instead_of_looping_forever() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, _| {
        call("grep", json!({"pattern": "nothing_matches_this"}))
    }));
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h.agent.run_turn("find it", AgentMode::Execute).await;
    assert_eq!(r.outcome, TurnOutcome::Stalled);
    assert!(r.stats.tool_calls <= 7, "{}", r.stats.tool_calls);
}

#[tokio::test]
async fn invalid_tool_calls_are_reported_back_and_counted() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ChatResponse {
            tool_calls: vec![kara_inference::ToolCall {
                id: "a".into(),
                name: "read_file".into(),
                arguments: "{not json".into(),
            }],
            ..Default::default()
        },
        call("teleport", json!({})),
        text("I could not complete the request."),
    ]));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h.agent.run_turn("look around", AgentMode::Execute).await;
    assert_eq!(r.stats.invalid_tool_calls, 2);
    let reqs = requests.lock().unwrap();
    assert!(last_tool_result(&reqs[1]).contains("not valid JSON"));
    assert!(last_tool_result(&reqs[2]).contains("unknown tool `teleport`"));
}

#[tokio::test]
async fn plan_mode_is_read_only_and_waits_for_approval() {
    if !have(python(), "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::new(vec![
        call("find_symbol", json!({"name": "apply_discount"})),
        call("edit_file", json!({"path": "shop/cart.py", "old_string": "percent / 100)", "new_string": "(100 - percent) / 100)"})),
        text("## Understanding\nDiscount returns the wrong amount.\n## Files likely to change\n- shop/cart.py\n## Tests to run\n- test/test_cart.py\nApprove?"),
        // After approval: execute.
        call("edit_file", json!({"path": "shop/cart.py", "old_string": "return round(self.total() * percent / 100)", "new_string": "return round(self.total() * (100 - percent) / 100)"})),
        call("run_test", json!({"files": ["test/test_cart.py"]})),
        text("Implemented the plan; tests pass."),
    ]));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Full, Arc::new(ApproveOrdinary));
    let r = h
        .agent
        .run_turn("Fix the discount bug", AgentMode::Plan)
        .await;
    assert_eq!(r.outcome, TurnOutcome::AwaitingApproval);
    assert!(r.changed_files.is_empty());
    assert!(
        repo.read("shop/cart.py").contains("percent / 100)"),
        "plan mode must not edit"
    );
    {
        let reqs = requests.lock().unwrap();
        assert!(last_tool_result(&reqs[2]).contains("not available in plan mode"));
        let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!tool_names.contains(&"edit_file") && tool_names.contains(&"read_file"));
    }
    assert!(h.agent.pending_plan().is_some());

    let r = h.agent.approve_plan().await.unwrap();
    assert_eq!(r.outcome, TurnOutcome::Completed);
    assert_eq!(r.changed_files, vec!["shop/cart.py"]);
    assert!(h.agent.pending_plan().is_none());
}

#[tokio::test]
async fn review_mode_receives_the_diff() {
    let repo = Repo::from_fixture("python-shop");
    repo.write(
        "shop/format.py",
        "def format_money(cents):\n    return str(cents)\n",
    );
    let provider = Arc::new(ScriptedProvider::new(vec![text(
        "## High\n- shop/format.py:2: format_money drops currency formatting; test/test_report.py will fail.\nOverall risk: high.",
    )]));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn("Review my current diff.", AgentMode::Review)
        .await;
    assert_eq!(r.outcome, TurnOutcome::Completed);
    let reqs = requests.lock().unwrap();
    let user = &reqs[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap()
        .content;
    assert!(
        user.contains("-    sign = \"-\" if cents < 0 else \"\""),
        "diff included: {user}"
    );
    assert!(reqs[0].messages[0].content.contains("Oracle"));
}

#[tokio::test]
async fn context_is_compacted_on_long_tasks() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| {
        if n < 30 {
            // Distinct reads so the stall guard does not trigger.
            call(
                "read_range",
                json!({"path": "shop/cart.py", "start_line": 1, "end_line": 30 + n}),
            )
        } else {
            text("done")
        }
    }));
    let requests = provider.requests();
    let settings = AgentSettings {
        context_window: 8192,
        ..Default::default()
    };
    let mut h = Harness::with_settings(
        &repo,
        provider,
        Mode::Workspace,
        Arc::new(DenyAll),
        settings,
    );
    let r = h.agent.run_turn("read a lot", AgentMode::Execute).await;
    assert_eq!(r.outcome, TurnOutcome::Completed);
    let reqs = requests.lock().unwrap();
    assert!(
        reqs.iter()
            .flat_map(|r| &r.messages)
            .any(|m| m.content.starts_with("[elided")),
        "older tool output was elided"
    );
}

#[tokio::test]
async fn claiming_done_while_tests_fail_is_pushed_back() {
    if !have(python(), "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|req: &ChatRequest, n| {
        let last = req.messages.last().unwrap();
        if last.role == Role::User && last.content.contains("still fails") {
            return call(
                "edit_file",
                json!({"path": "shop/cart.py", "old_string": "round(self.total() - percent)", "new_string": "round(self.total() * (100 - percent) / 100)"}),
            );
        }
        match n {
            0 => call(
                "edit_file",
                json!({"path": "shop/cart.py", "old_string": "round(self.total() * percent / 100)", "new_string": "round(self.total() - percent)"}),
            ),
            1 => call("run_test", json!({"files": ["test/test_cart.py"]})),
            // Claims success although the tests failed.
            2 => text("Fixed it, all good."),
            _ => {
                if req
                    .messages
                    .iter()
                    .rev()
                    .take(3)
                    .any(|m| m.role == Role::Tool && m.content.contains("PASSED"))
                {
                    text("Now the tests pass.")
                } else {
                    call(
                        "run_test",
                        json!({"files": ["test/test_cart.py"], "timeout_secs": 100 + n}),
                    )
                }
            }
        }
    }));
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn("fix the discount", AgentMode::Execute)
        .await;
    assert_eq!(r.outcome, TurnOutcome::Completed);
    assert!(r.last_test.unwrap().succeeded(), "{}", r.summary);
    assert!(!r.summary.contains("still failing"));
}

#[tokio::test]
async fn finishing_with_failing_tests_is_reported_honestly() {
    if !have(python(), "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        0 => call(
            "edit_file",
            json!({"path": "shop/cart.py", "old_string": "round(self.total() * percent / 100)", "new_string": "round(self.total() - percent)"}),
        ),
        1 => call("run_test", json!({"files": ["test/test_cart.py"]})),
        _ => text("Done, everything works."),
    }));
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn("fix the discount", AgentMode::Execute)
        .await;
    assert!(r.summary.contains("Note from Kara"), "{}", r.summary);
    assert!(r.summary.contains("still failing"));
}

#[tokio::test]
async fn claiming_an_edit_that_never_applied_is_caught() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        // The edit's old_string does not exist, so nothing changes.
        0 => call(
            "edit_file",
            json!({"path": "shop/cart.py", "old_string": "no such text", "new_string": "x"}),
        ),
        _ => text("I added the test successfully."),
    }));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h.agent.run_turn("add a test", AgentMode::Execute).await;
    assert!(r.changed_files.is_empty());
    assert!(r.summary.contains("no files were changed"), "{}", r.summary);
    let reqs = requests.lock().unwrap();
    assert!(reqs.iter().any(|q| q
        .messages
        .last()
        .unwrap()
        .content
        .contains("no files have been changed yet")));
}

#[tokio::test]
async fn requests_fit_a_small_context_window() {
    let repo = Repo::from_fixture("python-shop");
    repo.write(
        "big.py",
        &"value = 'some long line of code here'\n".repeat(700),
    );
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        0..=2 => call("read_file", json!({"path": "big.py", "start": n + 1})),
        _ => text("Read it."),
    }));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    h.agent.settings.context_window = 8192;
    let ask = "What is in the big file here?";
    h.agent.run_turn(ask, AgentMode::Execute).await;
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    for r in reqs.iter() {
        let messages: usize = r.messages.iter().map(|m| m.estimated_tokens()).sum();
        let tools: usize = r
            .tools
            .iter()
            .map(|t| (t.name.len() + t.description.len() + t.parameters.to_string().len()) / 3)
            .sum();
        assert!(messages + tools < 8192, "{messages} + {tools}");
        assert!(r.messages.iter().any(|m| m.content.starts_with(ask)));
    }
}

#[tokio::test]
async fn an_edit_that_breaks_the_file_is_not_accepted() {
    // The product looks for `python3`, which Windows runners may not have.
    if !have("python3", "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let before = repo.read("shop/cart.py");
    let line = before
        .lines()
        .find(|l| l.starts_with("class "))
        .unwrap()
        .to_string();
    let edit = move |old: &str, new: &str| {
        call(
            "edit_file",
            json!({"path": "shop/cart.py", "old_string": old, "new_string": new}),
        )
    };
    let provider = Arc::new(ScriptedProvider::from_fn(
        move |_: &ChatRequest, n| match n {
            0 => call("read_file", json!({"path": "shop/cart.py"})),
            1 => edit(&line, "class Broken("),
            2 => text("Done, verified."),
            3 => edit("class Broken(", &line),
            _ => text("Repaired."),
        },
    ));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    h.agent.settings.verify_after_edit = false;
    let r = h
        .agent
        .run_turn("rename the cart", AgentMode::Execute)
        .await;
    let reqs = requests.lock().unwrap();
    assert!(last_tool_result(&reqs[2]).contains("no longer parses"));
    let pushed_back = &reqs[3].messages.last().unwrap().content;
    assert!(pushed_back.contains("no longer parses"), "{pushed_back}");
    assert!(!last_tool_result(&reqs[4]).contains("no longer parses"));
    assert_eq!(repo.read("shop/cart.py"), before);
    assert!(!r.summary.contains("syntax error"), "{}", r.summary);
}

#[tokio::test]
async fn a_file_left_broken_is_reported_whatever_the_model_claims() {
    if !have("python3", "--version") {
        return;
    }
    let repo = Repo::from_fixture("python-shop");
    let line = repo
        .read("shop/cart.py")
        .lines()
        .find(|l| l.starts_with("class "))
        .unwrap()
        .to_string();
    let provider = Arc::new(ScriptedProvider::from_fn(
        move |_: &ChatRequest, n| match n {
            0 => call("read_file", json!({"path": "shop/cart.py"})),
            1 => call(
                "edit_file",
                json!({"path": "shop/cart.py", "old_string": line, "new_string": "class Broken("}),
            ),
            _ => text("The code is free of syntax errors."),
        },
    ));
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn("rename the cart", AgentMode::Execute)
        .await;
    assert!(
        r.summary.contains("left a syntax error in shop/cart.py"),
        "{}",
        r.summary
    );
}

#[tokio::test]
async fn a_broken_tool_call_or_a_full_context_does_not_end_the_turn() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        0 | 2 | 4 => call("read_file", json!({"path": "shop/cart.py", "start": n + 1})),
        1 => text(&format!(
            "{FAILS}500: Failed to parse tool call arguments as JSON"
        )),
        3 => text(&format!("{FAILS}400: exceed_context_size_error")),
        _ => text("The cart is in shop/cart.py."),
    }));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let r = h
        .agent
        .run_turn("explain the cart code here", AgentMode::Execute)
        .await;
    assert_eq!(r.outcome, TurnOutcome::Completed, "{}", r.summary);
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 6);
    assert!(reqs[2]
        .messages
        .iter()
        .any(|m| m.content.contains("not valid JSON")));
}

#[tokio::test]
async fn many_short_steps_still_fit_a_small_context_window() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        0..=39 => call(
            "grep",
            json!({"pattern": format!("no_such_name_{n}_{}", "x".repeat(300))}),
        ),
        _ => text("Nothing found."),
    }));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    h.agent.settings.context_window = 8192;
    let ask = "find these names in the code";
    h.agent.run_turn(ask, AgentMode::Execute).await;
    let reqs = requests.lock().unwrap();
    assert!(reqs.len() > 30, "{}", reqs.len());
    for r in reqs.iter() {
        let total: usize = r.messages.iter().map(|m| m.estimated_tokens()).sum();
        assert!(total < 6200, "{total}");
        assert!(r.messages.iter().any(|m| m.content.starts_with(ask)));
        // Every result still follows the call it answers.
        for (i, m) in r.messages.iter().enumerate() {
            if m.role == Role::Tool {
                assert!(matches!(
                    r.messages[i - 1].role,
                    Role::Tool | Role::Assistant
                ));
            }
        }
    }
}

#[tokio::test]
async fn each_request_only_adds_to_the_one_before() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        0..=4 => call("read_file", json!({"path": "shop/cart.py", "start": n + 1})),
        _ => text("The cart is in shop/cart.py."),
    }));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    h.agent
        .run_turn("explain the cart code here", AgentMode::Execute)
        .await;
    let reqs = requests.lock().unwrap();
    for pair in reqs.windows(2) {
        for (a, b) in pair[0].messages.iter().zip(&pair[1].messages) {
            assert_eq!(a.content, b.content, "a local model would re-read this");
        }
    }
}

#[tokio::test]
async fn an_answer_without_reading_code_is_sent_back_once() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::from_fn(|_: &ChatRequest, n| match n {
        1 => call("read_file", json!({"path": "shop/cart.py"})),
        _ => text("In shop/cart.py."),
    }));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let ask = "Where is the cart discount calculated?";
    let r = h.agent.run_turn(ask, AgentMode::Execute).await;
    assert_eq!((r.stats.model_calls, r.stats.tool_calls), (3, 1));
    h.agent.run_turn("thanks", AgentMode::Execute).await;
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 4, "small talk is not sent back");
    let last = &reqs[1].messages.last().unwrap().content;
    assert!(last.contains("without opening any file"), "{last}");
}

#[tokio::test]
async fn overview_questions_come_with_the_docs() {
    let repo = Repo::from_fixture("python-shop");
    let readme = std::fs::read_to_string(repo.path().join("README.md")).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text("A shop.")]));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    let ask = "Explain what this project does in a few sentences.";
    h.agent.run_turn(ask, AgentMode::Execute).await;
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let user = &reqs[0].messages.last().unwrap().content;
    let start: String = readme.trim().chars().take(200).collect();
    assert!(user.contains(&start), "{user}");
}

#[tokio::test]
async fn orientation_points_to_project_docs() {
    let repo = Repo::from_fixture("python-shop");
    let provider = Arc::new(ScriptedProvider::new(vec![text("ok")]));
    let requests = provider.requests();
    let mut h = Harness::new(&repo, provider, Mode::Workspace, Arc::new(DenyAll));
    h.agent
        .run_turn("Explain the architecture", AgentMode::Execute)
        .await;
    let reqs = requests.lock().unwrap();
    let user = &reqs[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap()
        .content;
    assert!(
        user.contains("Documentation (read these first for overview questions): README.md"),
        "{user}"
    );
    assert!(
        user.contains("Top-level directories: shop/ test/"),
        "{user}"
    );
}
