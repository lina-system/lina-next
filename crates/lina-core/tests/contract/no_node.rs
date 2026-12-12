use super::{
    Duration, NewTask, claim_run, eq, facts_with, goal, goals, item, join_machine, plan, queue_run,
    seq, setup_core, task,
};
use lina_core::nodes;

const GPU_TOOL: &str = "gpu-stand-in";
const LEASE: Duration = Duration::from_secs(600);

async fn assert_no_node(core: &super::Core, id: goals::TaskId, expected: bool) {
    let r = item(core, id.0).await;
    eq! { r["task"]["runs"][0]["state"] => "queued"; r["task"]["runs"][0]["no_node"] => expected; }
}
fn own_needs(title: &str, needs: goals::Needs) -> NewTask {
    NewTask {
        needs: goals::TaskNeeds::own(needs),
        ..task(title, None)
    }
}
async fn setup_task(
    db: &str,
    t: NewTask,
    tool: Option<&str>,
) -> (
    super::Database,
    super::Store,
    super::Magpie,
    super::Core,
    goals::TaskId,
) {
    let (db, store, m, core) = setup_core(db, vec![]).await;
    let (g, _) = goal(&store, "alpha", "Ship it").await;
    let first = plan(&store, g, &[t]).await[0];
    seq! { queue_run(&store, first, tool).await; (db, store, m, core, first) }
}
async fn join_os(
    s: &super::Store,
    name: &str,
    os: nodes::Os,
    tools: &[&str],
    gpus: &[(u32, u64)],
) -> nodes::MachineId {
    let (code, tok, f) = (
        format!("code-{name}"),
        format!("token-{name}"),
        facts_with(os, gpus, 1, 1, true, true),
    );
    join_machine(s, name, &code, &tok, tools, f).await
}

#[tokio::test]
async fn a_queued_run_reads_no_machine_until_a_machine_that_can_take_it_joins() {
    let (_db, s, _m, c, first) =
        setup_task("contract_no_machine", task("Write it", None), None).await;
    seq! { assert_eq!(item(&c, first.0).await["task"]["runs"].as_array().map(Vec::len), Some(1)); assert_no_node(&c, first, true).await; join_os(&s, "box", nodes::Os::Linux, &["codex"], &[]).await; assert_no_node(&c, first, false).await; }
}

#[tokio::test]
async fn a_run_waits_for_a_machine_that_has_what_its_task_needs() {
    let mac_task = own_needs(
        "Build the app",
        goals::Needs {
            os: Some(nodes::Os::Macos),
            ..Default::default()
        },
    );
    let (_db, s, _m, c, first) = setup_task("contract_task_needs", mac_task, None).await;
    let linux = join_os(&s, "box", nodes::Os::Linux, &["codex"], &[]).await;
    seq! { assert_no_node(&c, first, true).await; assert_eq!(claim_run(&s, linux, &["codex"], &[], LEASE).await, None); }
    let mac = join_os(&s, "mac", nodes::Os::Macos, &["codex"], &[]).await;
    seq! { assert_no_node(&c, first, false).await; assert_eq!(claim_run(&s, mac, &["codex"], &[], LEASE).await.map(|x| x.task), Some(first)); }
}

#[tokio::test]
async fn a_batch_run_waits_in_its_place_for_a_free_gpu_that_fits_and_takes_the_smallest() {
    let (_db, s, _m, c) = setup_core("contract_batch_gpu", vec![]).await;
    let (g, _) = goal(&s, "alpha", "Transcribe it").await;
    let gpu = |m| {
        own_needs(
            "Transcribe",
            goals::Needs {
                gpu_memory: Some(m),
                ..Default::default()
            },
        )
    };
    let ts = [gpu(16_000), task("Write it", None), gpu(64_000)];
    let [batch, plain, huge] = plan(&s, g, &ts).await.try_into().unwrap();
    let facts = facts_with(
        nodes::Os::Linux,
        &[(0, 48_000), (1, 24_000), (2, 8_000)],
        4,
        2,
        true,
        true,
    );
    let m = join_machine(&s, "box", "code-1", "token-1", &["codex"], facts).await;
    let claim = async |free: &[u32]| {
        claim_run(&s, m, &["codex"], free, LEASE)
            .await
            .map(|x| (x.task, x.gpu))
    };
    seq! {
        for q in [batch, plain, huge] { queue_run(&s, q, None).await; }
        assert_no_node(&c, batch, false).await;
        eq! { claim(&[2]).await => Some((plain, None)); claim(&[2]).await => None; claim(&[0, 1]).await => Some((batch, Some(1))); }
        assert_no_node(&c, huge, true).await;
        assert_eq!(claim(&[0, 1, 2]).await, None);
    }
}

#[tokio::test]
async fn a_run_that_names_no_tool_reads_no_machine_while_only_a_gpu_tool_is_joined() {
    let (_db, s, _m, c, first) =
        setup_task("contract_plain_vs_gpu", task("Write it", None), None).await;
    let r = join_os(&s, "render", nodes::Os::Linux, &[GPU_TOOL], &[(0, 16_000)]).await;
    seq! { assert_no_node(&c, first, true).await; assert_eq!(claim_run(&s, r, &[GPU_TOOL], &[0], LEASE).await.map(|x| x.task), None); join_os(&s, "coder", nodes::Os::Linux, &["codex"], &[]).await; assert_no_node(&c, first, false).await; }
}

#[tokio::test]
async fn a_run_that_names_a_gpu_tool_reads_no_machine_while_no_joined_gpu_fits_its_row() {
    let t = task("Transcribe", None);
    let (_db, s, _m, c, first) = setup_task("contract_named_gpu_small", t, Some(GPU_TOOL)).await;
    let small = join_os(&s, "small", nodes::Os::Linux, &[GPU_TOOL], &[(0, 4_000)]).await;
    seq! { assert_no_node(&c, first, true).await; assert_eq!(claim_run(&s, small, &[GPU_TOOL], &[0], LEASE).await.map(|x| x.task), None); join_os(&s, "fit", nodes::Os::Linux, &[GPU_TOOL], &[(0, 16_000)]).await; assert_no_node(&c, first, false).await; }
}
