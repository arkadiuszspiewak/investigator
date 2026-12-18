use super::*;
use http::{Request, Response};
use kube::client::Body;
use serde_json::Value;
use std::sync::Mutex;

fn investigation(status: Value) -> Investigation {
    serde_json::from_value(json!({
        "metadata": {"name": "test", "namespace": "ns", "uid": "inv-uid"},
        "spec": {"query": "investigate"},
        "status": status
    }))
    .unwrap()
}

fn add_follow_up(inv: &mut Investigation) {
    inv.spec
        .questions
        .push(investigator::crd::InvestigationQuestion {
            id: "q1".into(),
            query: "why?".into(),
        });
}

fn job(name: &str, condition: &str) -> Value {
    json!({
        "metadata": {
            "name": name, "uid": format!("{name}-uid"),
            "ownerReferences": [{
                "apiVersion": "investigator.openai.com/v1alpha1", "kind": "Investigation",
                "name": "test", "uid": "inv-uid", "controller": true
            }]
        },
        "status": {
            "conditions": [{"type": condition, "status": "True"}],
            "succeeded": u32::from(condition == "Complete"),
            "failed": u32::from(condition == "Failed")
        }
    })
}

async fn run_once(inv: Investigation, jobs: Vec<Value>) -> Vec<(String, Value)> {
    run_with_pods(inv, jobs, vec![]).await
}

// Exercise the real reconciler with an in-memory Kubernetes API.
async fn run_with_pods(
    inv: Investigation,
    jobs: Vec<Value>,
    pods: Vec<Value>,
) -> Vec<(String, Value)> {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let recorded = writes.clone();
    let resource = json!(inv);
    let service = tower::service_fn(move |request: Request<Body>| {
        let writes = recorded.clone();
        let jobs = jobs.clone();
        let pods = pods.clone();
        let resource = resource.clone();
        async move {
            let (parts, body) = request.into_parts();
            let path = parts.uri.path();
            let mut response = Response::builder();
            let value = match parts.method.as_str() {
                "GET" if path.ends_with("/pods") => json!({"items": pods}),
                "GET" => jobs
                    .into_iter()
                    .find(|j| {
                        path == format!(
                            "/apis/batch/v1/namespaces/ns/jobs/{}",
                            j["metadata"]["name"].as_str().unwrap()
                        )
                    })
                    .unwrap_or_else(|| json!({"code": 404, "reason": "NotFound"})),
                method => {
                    let bytes = body.collect_bytes().await.unwrap();
                    let data = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    writes
                        .lock()
                        .unwrap()
                        .push((format!("{method} {path}"), data));
                    if method == "PATCH" {
                        resource
                    } else {
                        json!({"metadata": {}})
                    }
                }
            };
            if value["code"] == 404 {
                response = response.status(404);
            }
            Ok::<_, std::convert::Infallible>(
                response
                    .body(Body::from(value.to_string().into_bytes()))
                    .unwrap(),
            )
        }
    });
    let context = Context {
        client: Client::new(service, "ns"),
        agent_job: AgentJobConfig::default(),
    };
    reconcile(Arc::new(inv), Arc::new(context)).await.unwrap();
    writes.lock().unwrap().clone()
}

#[tokio::test]
async fn saves_result_before_cleanup_and_runs_the_next_question() {
    let mut inv = investigation(json!({"phase": "Running", "jobName": "test-agent"}));
    let jobs = vec![job("test-agent", "Complete")];
    let pod = json!({
        "metadata": {"name": "test-agent-pod"},
        "status": {"containerStatuses": [{
            "name": "agent", "image": "agent:test", "imageID": "test",
            "ready": false, "restartCount": 0,
            "state": {"terminated": {"exitCode": 0, "message": "initial answer"}}
        }]}
    });
    let writes = run_with_pods(inv.clone(), jobs.clone(), vec![pod]).await;
    assert_eq!(writes.len(), 1);
    assert!(writes[0].0.ends_with("/status"));
    let status = &writes[0].1["status"];
    assert_eq!(status["phase"], "Succeeded");
    assert_eq!(status["result"], "initial answer");

    inv.status = Some(serde_json::from_value(status.clone()).unwrap());
    add_follow_up(&mut inv);
    let writes = run_once(inv, jobs).await;
    assert_eq!(writes.len(), 3);
    assert_eq!(
        writes[0].0,
        "DELETE /apis/batch/v1/namespaces/ns/jobs/test-agent"
    );
    assert_eq!(writes[1].0, "POST /apis/batch/v1/namespaces/ns/jobs");
    assert_eq!(writes[1].1["metadata"]["name"], "test-agent-q1");
    assert_eq!(writes[2].1["status"]["result"], "initial answer");
    assert_eq!(writes[2].1["status"]["phase"], "Pending");
}

#[tokio::test]
async fn cleans_up_saved_initial_and_follow_up_jobs_with_their_pods() {
    let mut inv = investigation(json!({
        "phase": "Succeeded", "result": "initial", "jobName": "test-agent-q1",
        "answers": [{"questionId": "q1", "result": "answer"}]
    }));
    add_follow_up(&mut inv);
    let jobs = vec![
        job("test-agent", "Complete"),
        job("test-agent-q1", "Complete"),
    ];
    let writes = run_once(inv.clone(), jobs).await;
    assert_eq!(writes.len(), 2);
    for ((request, params), name) in writes.iter().zip(["test-agent", "test-agent-q1"]) {
        assert_eq!(
            request,
            &format!("DELETE /apis/batch/v1/namespaces/ns/jobs/{name}")
        );
        assert_eq!(params["propagationPolicy"], "Background");
        assert_eq!(params["preconditions"]["uid"], format!("{name}-uid"));
    }
    assert!(run_once(inv, vec![]).await.is_empty());
}

#[tokio::test]
async fn cleans_up_failed_job_without_restarting_it() {
    let inv = investigation(json!({"phase": "Failed", "jobName": "test-agent"}));
    let writes = run_once(inv.clone(), vec![job("test-agent", "Failed")]).await;
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].0,
        "DELETE /apis/batch/v1/namespaces/ns/jobs/test-agent"
    );
    assert!(run_once(inv, vec![]).await.is_empty());
}

#[tokio::test]
async fn failed_follow_up_is_not_recreated_after_cleanup() {
    let mut inv =
        investigation(json!({"phase": "Failed", "result": "initial", "jobName": "test-agent-q1"}));
    add_follow_up(&mut inv);
    assert!(run_once(inv, vec![]).await.is_empty());
}

#[tokio::test]
async fn leaves_active_and_unrelated_jobs_alone() {
    let inv =
        investigation(json!({"phase": "Succeeded", "result": "done", "jobName": "test-agent"}));
    let mut unrelated = job("test-agent", "Complete");
    unrelated["metadata"]["ownerReferences"][0]["uid"] = json!("different");
    assert!(
        run_once(investigation(Value::Null), vec![unrelated.clone()])
            .await
            .is_empty()
    );
    assert!(run_once(inv.clone(), vec![unrelated]).await.is_empty());
    assert!(
        run_once(inv, vec![job("test-agent", "FailureTarget")])
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn missing_output_is_recorded_as_failure_before_cleanup() {
    let inv = investigation(json!({"phase": "Running", "jobName": "test-agent"}));
    let writes = run_once(inv, vec![job("test-agent", "Complete")]).await;
    assert_eq!(writes.len(), 1);
    assert!(writes[0].0.ends_with("/status"));
    assert_eq!(writes[0].1["status"]["phase"], "Failed");
    assert!(writes[0].1["status"]["message"].is_string());
}
