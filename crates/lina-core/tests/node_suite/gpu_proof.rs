//! GPU proof reservation and fit checks on Linux (lina#1605).

use std::fs;
use std::path::PathBuf;

use lina_core::goals::Needs;
use lina_core::nodes::MachineId;
use serde_json::Value;

use super::lina_node::Runner;
use super::{Harness, LEASE, TaskOpts, eventually};

const GPU_TOOL: &str = "gpu-stand-in";
const GPU_STAND_IN: &str = r#"#!/bin/sh
here=$(dirname "$0")
if [ "$1" = --version ]; then touch "$here/asked"; echo 1; exit 0; fi
echo "$CUDA_DEVICE_ORDER $CUDA_VISIBLE_DEVICES" >> "$here/started"
brief=$(cat)
n=0
while [ ! -e "$here/release" ]; do n=$((n+1)); [ $n -le 200 ] || exit 1; sleep 0.1; done
exec /bin/sh -ec "$brief"
"#;

struct Machine {
    h: Harness,
    _runner: Runner,
    folder: PathBuf,
    id: MachineId,
}

async fn machine(name: &str, memory: u64) -> Machine {
    let h = Harness::with_args(&format!("tool_gpu_{name}"), &["--lease", LEASE]).await;
    let (id, token) = h.join(name).await;
    h.install("lina-gpu-stand-in", GPU_STAND_IN);
    h.install("nvidia-smi", &format!("#!/bin/sh\necho '0, {memory}'\n"));
    let folder = h.dir("machine");
    let runner = h.runner("machine", &token, 2, &[]);
    Machine {
        h,
        _runner: runner,
        folder,
        id,
    }
}

async fn reported(m: &Machine) -> (Value, Value) {
    m.h.shared(async |tx| {
        let r = tx
            .query_one(
                "SELECT tools::text, failing::text FROM public.nodes WHERE node_id = $1",
                &[&m.id.0],
            )
            .await?;
        Ok((
            serde_json::from_str(&r.get::<_, String>(0)).unwrap(),
            serde_json::from_str(&r.get::<_, String>(1)).unwrap(),
        ))
    })
    .await
}

async fn takes(m: &Machine, tool: &str) {
    eventually("tool not reported", async || {
        reported(m).await.0.get(tool).map(|_| ())
    })
    .await;
}

#[tokio::test]
async fn a_gpu_tools_own_proof_holds_the_gpu_it_runs_on_until_it_passes() {
    let m = machine("fits", 16000).await;
    let on = eventually("proof did not start", async || {
        fs::read_to_string(m.h.bin.join("started"))
            .ok()
            .filter(|t| t.ends_with('\n'))
    })
    .await;
    assert_eq!(on, "PCI_BUS_ID 0\n");

    takes(&m, "claude").await;
    let opts = TaskOpts {
        title: "train",
        purpose: "train",
        done_when: "it is trained",
        brief: "true",
        tool: Some("claude"),
        needs: Needs {
            gpu_memory: Some(8000),
            ..Needs::NONE
        },
        ..Default::default()
    };
    let (_, _, batch) = m.h.queue_one("train", opts).await;
    m.h.polls(m.id, 3).await;
    assert_eq!(m.h.run_state(batch).await, "queued");
    assert!(reported(&m).await.0.get(GPU_TOOL).is_none());

    fs::write(m.h.bin.join("release"), "").unwrap();
    takes(&m, GPU_TOOL).await;
    eventually("batch run stayed queued", async || {
        (m.h.run_state(batch).await != "queued").then_some(())
    })
    .await;
    assert!(reported(&m).await.1.get(GPU_TOOL).is_none());
}

#[tokio::test]
async fn a_machine_with_no_gpu_that_fits_neither_proves_nor_reports_the_tool() {
    let m = machine("small", 4000).await;
    takes(&m, "claude").await;
    m.h.polls(m.id, 3).await;
    let (tools, failing) = reported(&m).await;
    assert!(tools.get(GPU_TOOL).is_none(), "{tools}");
    assert!(failing.get(GPU_TOOL).is_none(), "{failing}");
    assert!(!m.h.bin.join("asked").exists());
    assert!(!m.folder.join(format!("proof-{GPU_TOOL}")).exists());
}
