use std::{collections::BTreeMap, sync::Arc, time::Duration};

use futures::StreamExt;
use k8s_openapi::api::{
    batch::v1::{Job, JobCondition},
    core::v1::{
        Affinity, Container, EmptyDirVolumeSource, EnvVar, EnvVarSource, KeyToPath, Pod, PodSpec,
        PodTemplateSpec, SecretKeySelector, SecretVolumeSource, Toleration, Volume, VolumeMount,
    },
};
use kube::{
    Api, Client, Resource, ResourceExt,
    api::{DeleteParams, ListParams, ObjectMeta, Patch, PatchParams, PostParams, Preconditions},
    runtime::{
        controller::{Action, Controller},
        watcher,
    },
};
use serde_json::json;

use crate::error::ReconcileError;
use investigator::crd::{Investigation, InvestigationAnswer, InvestigationStatus};

#[derive(Clone, Debug, PartialEq)]
enum AgentProvider {
    OpenAi,
    Bedrock {
        region: String,
        project_id: String,
        api: Option<BedrockApi>,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum AgentRuntime {
    Codex,
    Bedrock,
}

#[derive(Clone, Debug, PartialEq)]
enum BedrockApi {
    Responses,
    ChatCompletions,
}

impl BedrockApi {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "responses" => Ok(Self::Responses),
            "chatCompletions" => Ok(Self::ChatCompletions),
            _ => Err(format!("unsupported Bedrock agent API: {value}")),
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::ChatCompletions => "chatCompletions",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum AgentAuth {
    ApiKey {
        secret_name: String,
        secret_key: String,
    },
    AuthJson {
        secret_name: String,
        secret_key: String,
    },
    WorkloadIdentity,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct McpServer {
    name: String,
    url: String,
}

#[derive(Clone)]
struct Context {
    client: Client,
    agent_job: AgentJobConfig,
}

#[derive(Clone, Debug)]
pub struct AgentJobConfig {
    image: String,
    runtime: AgentRuntime,
    service_account_name: String,
    model: String,
    provider: AgentProvider,
    auth: AgentAuth,
    mcp_servers: Vec<McpServer>,
    node_selector: BTreeMap<String, String>,
    affinity: Option<Affinity>,
    tolerations: Vec<Toleration>,
}

impl AgentJobConfig {
    pub fn from_env() -> Result<Self, String> {
        let runtime_name = required_env("INVESTIGATOR_AGENT_RUNTIME")?;
        let runtime = match runtime_name.as_str() {
            "codex" => AgentRuntime::Codex,
            "bedrock" => AgentRuntime::Bedrock,
            _ => return Err(format!("unsupported agent runtime: {runtime_name}")),
        };
        let provider_name =
            std::env::var("INVESTIGATOR_AGENT_PROVIDER").unwrap_or_else(|_| "openai".to_owned());
        let model = required_env("INVESTIGATOR_AGENT_MODEL")?;
        let provider = match provider_name.as_str() {
            "openai" => AgentProvider::OpenAi,
            "bedrock" => AgentProvider::Bedrock {
                region: required_env("INVESTIGATOR_AGENT_REGION")?,
                project_id: required_project_id()?,
                api: std::env::var("INVESTIGATOR_AGENT_API")
                    .ok()
                    .map(|value| BedrockApi::parse(&value))
                    .transpose()?,
            },
            _ => return Err(format!("unsupported agent provider: {provider_name}")),
        };
        let auth_name =
            std::env::var("INVESTIGATOR_AGENT_AUTH_TYPE").unwrap_or_else(|_| "apiKey".to_owned());
        let auth = match auth_name.as_str() {
            "apiKey" => AgentAuth::ApiKey {
                secret_name: required_env("INVESTIGATOR_AGENT_API_KEY_SECRET_NAME")?,
                secret_key: required_env("INVESTIGATOR_AGENT_API_KEY_SECRET_KEY")?,
            },
            "authJson" => AgentAuth::AuthJson {
                secret_name: required_env("INVESTIGATOR_AGENT_AUTH_JSON_SECRET_NAME")?,
                secret_key: required_env("INVESTIGATOR_AGENT_AUTH_JSON_SECRET_KEY")?,
            },
            "workloadIdentity" => AgentAuth::WorkloadIdentity,
            _ => return Err(format!("unsupported agent auth type: {auth_name}")),
        };
        match (&provider, &auth) {
            (AgentProvider::OpenAi, AgentAuth::WorkloadIdentity)
            | (AgentProvider::Bedrock { .. }, AgentAuth::AuthJson { .. }) => {
                return Err(format!(
                    "invalid provider/auth combination: {provider_name}/{auth_name}"
                ));
            }
            _ => {}
        }
        match (&runtime, &provider) {
            (AgentRuntime::Bedrock, AgentProvider::OpenAi) => {
                return Err("the bedrock runtime only supports the bedrock provider".to_owned());
            }
            (AgentRuntime::Bedrock, AgentProvider::Bedrock { api: None, .. }) => {
                return Err("INVESTIGATOR_AGENT_API is required for the bedrock runtime".to_owned());
            }
            (AgentRuntime::Codex, AgentProvider::Bedrock { api: Some(_), .. }) => {
                return Err(
                    "INVESTIGATOR_AGENT_API must not be set for the codex runtime".to_owned(),
                );
            }
            (AgentRuntime::Codex, AgentProvider::Bedrock { .. })
                if !model.starts_with("openai.") =>
            {
                return Err(
                    "the codex runtime only supports Bedrock OpenAI model IDs beginning with openai."
                        .to_owned(),
                );
            }
            _ => {}
        }
        Ok(Self {
            image: required_agent_image()?,
            runtime,
            service_account_name: std::env::var("INVESTIGATOR_AGENT_SERVICE_ACCOUNT")
                .unwrap_or_else(|_| "investigator-agent".to_owned()),
            model,
            provider,
            auth,
            mcp_servers: serde_json::from_str(
                &std::env::var("INVESTIGATOR_MCP_SERVERS").unwrap_or_else(|_| "[]".to_owned()),
            )
            .map_err(|error| error.to_string())?,
            node_selector: serde_json::from_str(
                &std::env::var("INVESTIGATOR_AGENT_JOB_NODE_SELECTOR")
                    .unwrap_or_else(|_| "{}".to_owned()),
            )
            .map_err(|error| error.to_string())?,
            affinity: serde_json::from_str(
                &std::env::var("INVESTIGATOR_AGENT_JOB_AFFINITY")
                    .unwrap_or_else(|_| "null".to_owned()),
            )
            .map_err(|error| error.to_string())?,
            tolerations: serde_json::from_str(
                &std::env::var("INVESTIGATOR_AGENT_JOB_TOLERATIONS")
                    .unwrap_or_else(|_| "[]".to_owned()),
            )
            .map_err(|error| error.to_string())?,
        })
    }
}

impl Default for AgentJobConfig {
    fn default() -> Self {
        Self {
            image: "agent:test".to_owned(),
            runtime: AgentRuntime::Codex,
            service_account_name: "investigator-agent".to_owned(),
            model: "gpt-5.6-terra".to_owned(),
            provider: AgentProvider::OpenAi,
            auth: AgentAuth::ApiKey {
                secret_name: "openai-api-key".to_owned(),
                secret_key: "api-key".to_owned(),
            },
            mcp_servers: vec![],
            node_selector: BTreeMap::new(),
            affinity: None,
            tolerations: vec![],
        }
    }
}

fn required_env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("missing required environment variable {name}"))
}

fn required_agent_image() -> Result<String, String> {
    let image = required_env("INVESTIGATOR_AGENT_IMAGE")?;
    if image.ends_with(":latest") {
        return Err(
            "INVESTIGATOR_AGENT_IMAGE must use an immutable version tag or digest".to_owned(),
        );
    }
    Ok(image)
}

fn required_project_id() -> Result<String, String> {
    let project_id = required_env("INVESTIGATOR_AGENT_PROJECT_ID")?;
    if project_id.len() <= 5
        || !project_id.starts_with("proj_")
        || !project_id[5..]
            .chars()
            .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit())
    {
        return Err(
            "INVESTIGATOR_AGENT_PROJECT_ID must be a Bedrock project ID beginning with proj_"
                .to_owned(),
        );
    }
    Ok(project_id)
}

pub async fn run(client: Client, agent_job: AgentJobConfig) {
    let investigations = Api::<Investigation>::all(client.clone());
    Controller::new(investigations, watcher::Config::default())
        .owns(Api::<Job>::all(client.clone()), watcher::Config::default())
        .run(
            reconcile,
            error_policy,
            Arc::new(Context { client, agent_job }),
        )
        .for_each(|result| async move {
            match result {
                Ok(object) => tracing::info!(
                    event = "investigation_reconciled",
                    object = ?object,
                ),
                Err(error) => tracing::error!(
                    event = "investigation_reconciliation_failed",
                    error = %error,
                ),
            }
        })
        .await;
}

async fn reconcile(
    investigation: Arc<Investigation>,
    context: Arc<Context>,
) -> Result<Action, ReconcileError> {
    let namespace = investigation
        .namespace()
        .ok_or(ReconcileError::MissingNamespace)?;
    let previous = investigation.status.clone().unwrap_or_default();
    let turn = next_turn(&investigation, &previous);
    let jobs = Api::<Job>::namespaced(context.client.clone(), &namespace);

    // Only clean up turns observed in persisted status. This also covers a restart
    // between saving an answer and deleting the Job, and Jobs from older versions.
    if matches!(previous.phase.as_deref(), Some("Succeeded" | "Failed")) {
        let failed = previous.phase.as_deref() == Some("Failed");
        let finished_count = match turn {
            Some(next) => next + usize::from(failed), // a failed turn has no answer
            None => investigation.spec.questions.len() + 1,
        };
        for index in 0..finished_count {
            cleanup_job(&jobs, &investigation, &job_name(&investigation, index)).await?;
        }
        if failed {
            return Ok(Action::await_change());
        }
    }

    let Some(turn) = turn else {
        let status = InvestigationStatus {
            phase: Some("Succeeded".to_owned()),
            observed_generation: investigation.metadata.generation,
            ..previous
        };
        patch_status(&context.client, &namespace, &investigation, status).await?;
        return Ok(Action::await_change());
    };
    let job_name = job_name(&investigation, turn);
    let existing_job = jobs.get_opt(&job_name).await?;
    if let Some(job) = existing_job.as_ref()
        && !job_is_owned_by(job, &investigation)
    {
        tracing::warn!(event = "agent_job_name_conflict", %namespace, %job_name);
        return Ok(Action::requeue(Duration::from_secs(30)));
    }

    let mut status = InvestigationStatus {
        job_name: Some(job_name.clone()),
        observed_generation: investigation.metadata.generation,
        result: previous.result,
        answers: previous.answers,
        ..Default::default()
    };
    let phase = match existing_job.as_ref().and_then(terminal_condition) {
        None if existing_job.is_none() => {
            jobs.create(
                &PostParams::default(),
                &agent_job(
                    &investigation,
                    job_name,
                    conversation_prompt(&investigation, &status, turn),
                    &context.agent_job,
                )?,
            )
            .await?;
            "Pending"
        }
        None => "Running",
        Some(condition) if condition.type_ == "Failed" => {
            status.message = condition.message.clone();
            "Failed"
        }
        Some(_) => match agent_result(&context.client, &namespace, &job_name).await? {
            Some(result) => {
                if turn == 0 {
                    status.result = Some(result);
                } else {
                    status.answers.push(InvestigationAnswer {
                        question_id: investigation.spec.questions[turn - 1].id.clone(),
                        result,
                    });
                }
                "Succeeded"
            }
            None => {
                status.message = Some("Agent completed without a result".to_owned());
                "Failed"
            }
        },
    };
    status.phase = Some(phase.to_owned());
    patch_status(&context.client, &namespace, &investigation, status).await?;

    Ok(Action::requeue(Duration::from_secs(10)))
}

fn job_name(investigation: &Investigation, turn: usize) -> String {
    if turn == 0 {
        format!("{}-agent", investigation.name_any())
    } else {
        format!("{}-agent-q{turn}", investigation.name_any())
    }
}

fn terminal_condition(job: &Job) -> Option<&JobCondition> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|condition| {
            condition.status == "True" && matches!(condition.type_.as_str(), "Complete" | "Failed")
        })
}

async fn cleanup_job(
    jobs: &Api<Job>,
    investigation: &Investigation,
    name: &str,
) -> Result<(), ReconcileError> {
    let Some(job) = jobs.get_opt(name).await? else {
        return Ok(());
    };
    if !job_is_owned_by(&job, investigation)
        || terminal_condition(&job).is_none()
        || job.metadata.deletion_timestamp.is_some()
    {
        return Ok(());
    }
    let params = DeleteParams::background().preconditions(Preconditions {
        uid: job.metadata.uid,
        ..Default::default()
    });
    match jobs.delete(name, &params).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(status)) if status.is_not_found() => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn patch_status(
    client: &Client,
    namespace: &str,
    investigation: &Investigation,
    status: InvestigationStatus,
) -> Result<(), ReconcileError> {
    if investigation.status.as_ref() != Some(&status) {
        Api::<Investigation>::namespaced(client.clone(), namespace)
            .patch_status(
                &investigation.name_any(),
                &PatchParams::default(),
                &Patch::Merge(json!({ "status": status })),
            )
            .await?;
    }
    Ok(())
}

fn next_turn(investigation: &Investigation, status: &InvestigationStatus) -> Option<usize> {
    if status.result.is_none() {
        return Some(0);
    }
    investigation
        .spec
        .questions
        .iter()
        .position(|question| !status.answers.iter().any(|a| a.question_id == question.id))
        .map(|index| index + 1)
}

fn conversation_prompt(
    investigation: &Investigation,
    status: &InvestigationStatus,
    turn: usize,
) -> String {
    if turn == 0 {
        return investigation.spec.query.clone();
    }
    let mut prompt = format!(
        "Continue this investigation using the prior conversation as context.\n\nInitial question:\n{}\n\nInitial answer:\n{}",
        investigation.spec.query,
        status.result.as_deref().unwrap_or_default()
    );
    for question in investigation.spec.questions.iter().take(turn - 1) {
        if let Some(answer) = status.answers.iter().find(|a| a.question_id == question.id) {
            prompt.push_str(&format!(
                "\n\nFollow-up question:\n{}\n\nAnswer:\n{}",
                question.query, answer.result
            ));
        }
    }
    prompt.push_str(&format!(
        "\n\nNew follow-up question:\n{}",
        investigation.spec.questions[turn - 1].query
    ));
    prompt
}

async fn agent_result(
    client: &Client,
    namespace: &str,
    job_name: &str,
) -> Result<Option<String>, ReconcileError> {
    let pods = Api::<Pod>::namespaced(client.clone(), namespace);
    let pods = pods
        .list(&ListParams::default().labels(&format!("job-name={job_name}")))
        .await?;
    Ok(pods.items.iter().find_map(pod_result))
}

fn pod_result(pod: &Pod) -> Option<String> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|status| status.name == "agent")?
        .state
        .as_ref()?
        .terminated
        .as_ref()?
        .message
        .clone()
        .filter(|message| !message.is_empty())
}

fn job_is_owned_by(job: &Job, investigation: &Investigation) -> bool {
    investigation.metadata.uid.as_ref().is_some_and(|uid| {
        job.metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| {
                owners
                    .iter()
                    .any(|owner| owner.controller == Some(true) && owner.uid == *uid)
            })
    })
}

fn agent_job(
    investigation: &Investigation,
    name: String,
    prompt: String,
    config: &AgentJobConfig,
) -> Result<Job, ReconcileError> {
    let owner_reference = investigation
        .controller_owner_ref(&())
        .ok_or(ReconcileError::MissingOwnerReference)?;
    let mcp_servers = serde_json::to_string(&config.mcp_servers)?;
    let (mut auth_env, init_containers, volumes, volume_mounts) =
        agent_auth(config, &config.image)?;
    auth_env.push(EnvVar {
        name: "INVESTIGATOR_AGENT_MODEL".to_owned(),
        value: Some(config.model.clone()),
        ..Default::default()
    });
    auth_env.push(EnvVar {
        name: "INVESTIGATOR_AGENT_RUNTIME".to_owned(),
        value: Some(
            match config.runtime {
                AgentRuntime::Codex => "codex",
                AgentRuntime::Bedrock => "bedrock",
            }
            .to_owned(),
        ),
        ..Default::default()
    });
    match &config.provider {
        AgentProvider::OpenAi => auth_env.push(EnvVar {
            name: "INVESTIGATOR_AGENT_PROVIDER".to_owned(),
            value: Some("openai".to_owned()),
            ..Default::default()
        }),
        AgentProvider::Bedrock {
            region,
            project_id,
            api,
        } => {
            auth_env.push(EnvVar {
                name: "INVESTIGATOR_AGENT_PROVIDER".to_owned(),
                value: Some("bedrock".to_owned()),
                ..Default::default()
            });
            auth_env.push(EnvVar {
                name: "AWS_REGION".to_owned(),
                value: Some(region.clone()),
                ..Default::default()
            });
            auth_env.push(EnvVar {
                name: "BEDROCK_BASE_URL".to_owned(),
                value: Some(format!(
                    "https://bedrock-mantle.{region}.api.aws{}",
                    match config.runtime {
                        AgentRuntime::Codex => "/openai/v1",
                        AgentRuntime::Bedrock => "/v1",
                    }
                )),
                ..Default::default()
            });
            if let Some(api) = api {
                auth_env.push(EnvVar {
                    name: "BEDROCK_API".to_owned(),
                    value: Some(api.as_str().to_owned()),
                    ..Default::default()
                });
            }
            auth_env.push(EnvVar {
                name: "BEDROCK_PROJECT_ID".to_owned(),
                value: Some(project_id.clone()),
                ..Default::default()
            });
        }
    }
    Ok(Job {
        metadata: ObjectMeta {
            name: Some(name),
            owner_references: Some(vec![owner_reference]),
            ..Default::default()
        },
        spec: Some(k8s_openapi::api::batch::v1::JobSpec {
            backoff_limit: Some(0),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(
                        [(
                            "app.kubernetes.io/name".to_owned(),
                            "investigator-agent".to_owned(),
                        )]
                        .into(),
                    ),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    restart_policy: Some("Never".to_owned()),
                    service_account_name: Some(config.service_account_name.clone()),
                    node_selector: (!config.node_selector.is_empty())
                        .then(|| config.node_selector.clone()),
                    affinity: config.affinity.clone(),
                    tolerations: (!config.tolerations.is_empty())
                        .then(|| config.tolerations.clone()),
                    containers: vec![Container {
                        name: "agent".to_owned(),
                        image: Some(config.image.clone()),
                        args: Some(agent_args(config, prompt)),
                        env: Some({
                            let mut env = vec![EnvVar {
                                name: "INVESTIGATOR_MCP_SERVERS".to_owned(),
                                value: Some(mcp_servers),
                                ..Default::default()
                            }];
                            env.append(&mut auth_env);
                            env
                        }),
                        volume_mounts: Some(volume_mounts),
                        ..Default::default()
                    }],
                    init_containers,
                    volumes: Some(volumes),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn agent_args(config: &AgentJobConfig, prompt: String) -> Vec<String> {
    if config.runtime == AgentRuntime::Bedrock {
        return vec![prompt];
    }
    let mut args = vec![
        "exec".to_owned(),
        "--approve-for-me".to_owned(),
        "--skip-git-repo-check".to_owned(),
        "--output-last-message".to_owned(),
        "/dev/termination-log".to_owned(),
        "--model".to_owned(),
        config.model.clone(),
    ];
    if let AgentProvider::Bedrock {
        region, project_id, ..
    } = &config.provider
    {
        args.extend([
            "-c".to_owned(),
            "model_provider=\"amazon-bedrock\"".to_owned(),
            "-c".to_owned(),
            format!(
                "model_providers.amazon-bedrock.base_url=\"https://bedrock-mantle.{region}.api.aws/openai/v1\""
            ),
            "-c".to_owned(),
            format!("model_providers.amazon-bedrock.http_headers={{\"OpenAI-Project\"=\"{project_id}\"}}"),
        ]);
        match &config.auth {
            AgentAuth::ApiKey { .. } => args.extend([
                "-c".to_owned(),
                "model_providers.amazon-bedrock.auth.command=\"/usr/bin/printenv\"".to_owned(),
                "-c".to_owned(),
                "model_providers.amazon-bedrock.auth.args=[\"BEDROCK_API_KEY\"]".to_owned(),
                "-c".to_owned(),
                "model_providers.amazon-bedrock.auth.refresh_interval_ms=0".to_owned(),
            ]),
            AgentAuth::WorkloadIdentity => args.extend([
                "-c".to_owned(),
                format!("model_providers.amazon-bedrock.aws.region=\"{region}\""),
            ]),
            AgentAuth::AuthJson { .. } => unreachable!("Bedrock auth.json is rejected at startup"),
        }
    }
    args.push(prompt);
    args
}

type AgentAuthResources = (
    Vec<EnvVar>,
    Option<Vec<Container>>,
    Vec<Volume>,
    Vec<VolumeMount>,
);

fn agent_auth(
    config: &AgentJobConfig,
    agent_image: &str,
) -> Result<AgentAuthResources, ReconcileError> {
    let codex_home = Volume {
        name: "codex-home".to_owned(),
        empty_dir: Some(EmptyDirVolumeSource::default()),
        ..Default::default()
    };
    let codex_home_mount = VolumeMount {
        name: "codex-home".to_owned(),
        mount_path: "/home/codex/.codex".to_owned(),
        ..Default::default()
    };
    let codex_home_resources = || match config.runtime {
        AgentRuntime::Codex => (vec![codex_home.clone()], vec![codex_home_mount.clone()]),
        AgentRuntime::Bedrock => (vec![], vec![]),
    };

    match &config.auth {
        AgentAuth::ApiKey {
            secret_name,
            secret_key,
        } => {
            let (volumes, mounts) = codex_home_resources();
            Ok((
                vec![EnvVar {
                    name: match config.provider {
                        AgentProvider::OpenAi => "OPENAI_API_KEY",
                        AgentProvider::Bedrock { .. } => "BEDROCK_API_KEY",
                    }
                    .to_owned(),
                    value_from: Some(EnvVarSource {
                        secret_key_ref: Some(SecretKeySelector {
                            name: secret_name.clone(),
                            key: secret_key.clone(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                None,
                volumes,
                mounts,
            ))
        }
        AgentAuth::AuthJson {
            secret_name,
            secret_key,
        } => {
            let auth_input = Volume {
                name: "codex-auth".to_owned(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(secret_name.clone()),
                    items: Some(vec![KeyToPath {
                        key: secret_key.clone(),
                        path: "auth.json".to_owned(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let init = Container {
                name: "install-codex-auth".to_owned(),
                image: Some(agent_image.to_owned()),
                command: Some(vec!["/bin/sh".to_owned(), "-c".to_owned()]),
                args: Some(vec![
                    "cp /var/run/codex-auth/auth.json /home/codex/.codex/auth.json && chmod 0600 /home/codex/.codex/auth.json"
                        .to_owned(),
                ]),
                volume_mounts: Some(vec![
                    VolumeMount {
                        name: "codex-auth".to_owned(),
                        mount_path: "/var/run/codex-auth".to_owned(),
                        read_only: Some(true),
                        ..Default::default()
                    },
                    codex_home_mount.clone(),
                ]),
                ..Default::default()
            };
            Ok((
                vec![EnvVar {
                    name: "CODEX_HOME".to_owned(),
                    value: Some("/home/codex/.codex".to_owned()),
                    ..Default::default()
                }],
                Some(vec![init]),
                vec![codex_home, auth_input],
                vec![codex_home_mount],
            ))
        }
        AgentAuth::WorkloadIdentity => {
            let (volumes, mounts) = codex_home_resources();
            Ok((vec![], None, volumes, mounts))
        }
    }
}

fn error_policy(_: Arc<Investigation>, error: &ReconcileError, _: Arc<Context>) -> Action {
    tracing::warn!(
        event = "investigation_reconciliation_retry_scheduled",
        error = %error,
    );
    Action::requeue(Duration::from_secs(30))
}

#[cfg(test)]
mod cleanup_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use investigator::crd::InvestigationSpec;
    use std::collections::BTreeMap;

    fn config_with_auth(auth: AgentAuth) -> AgentJobConfig {
        AgentJobConfig {
            auth,
            ..AgentJobConfig::default()
        }
    }

    #[test]
    fn api_key_auth_uses_secret_key_ref() {
        let config = config_with_auth(AgentAuth::ApiKey {
            secret_name: "openai".into(),
            secret_key: "api-key".into(),
        });

        let (env, init, volumes, mounts) = agent_auth(&config, "agent:test").unwrap();
        let selector = env[0].value_from.clone().unwrap().secret_key_ref.unwrap();
        assert_eq!(env[0].name, "OPENAI_API_KEY");
        assert_eq!(selector.name, "openai");
        assert_eq!(selector.key, "api-key");
        assert!(init.is_none());
        assert_eq!(volumes.len(), 1);
        assert_eq!(mounts[0].mount_path, "/home/codex/.codex");
    }

    #[test]
    fn auth_json_uses_init_container_and_writable_codex_home() {
        let config = config_with_auth(AgentAuth::AuthJson {
            secret_name: "codex-auth".into(),
            secret_key: "credentials.json".into(),
        });

        let (env, init, volumes, mounts) = agent_auth(&config, "agent:test").unwrap();
        let init = init.unwrap();
        assert_eq!(env[0].name, "CODEX_HOME");
        assert_eq!(env[0].value.as_deref(), Some("/home/codex/.codex"));
        assert_eq!(init[0].image.as_deref(), Some("agent:test"));
        assert_eq!(volumes.len(), 2);
        assert_eq!(mounts[0].name, "codex-home");
    }

    #[test]
    fn codex_bedrock_workload_identity_uses_codex_contract() {
        let config = AgentJobConfig {
            provider: AgentProvider::Bedrock {
                region: "us-east-1".into(),
                project_id: "proj_investigator".into(),
                api: None,
            },
            model: "openai.gpt-5.6-terra".into(),
            auth: AgentAuth::WorkloadIdentity,
            ..AgentJobConfig::default()
        };
        let (env, init, _, _) = agent_auth(&config, "agent:test").unwrap();
        assert!(init.is_none());
        assert!(env.is_empty());
        let args = agent_args(&config, "investigate".into());
        assert!(
            args.iter()
                .any(|arg| arg == "model_provider=\"amazon-bedrock\"")
        );
        assert!(args.iter().any(|arg| {
            arg == "model_providers.amazon-bedrock.base_url=\"https://bedrock-mantle.us-east-1.api.aws/openai/v1\""
        }));
        assert!(
            args.iter()
                .any(|arg| { arg == "model_providers.amazon-bedrock.aws.region=\"us-east-1\"" })
        );
    }

    #[test]
    fn bedrock_api_key_uses_secret_and_native_agent_prompt_contract() {
        let config = AgentJobConfig {
            provider: AgentProvider::Bedrock {
                region: "eu-central-1".into(),
                project_id: "proj_investigator".into(),
                api: Some(BedrockApi::Responses),
            },
            runtime: AgentRuntime::Bedrock,
            model: "openai.gpt-oss-120b".into(),
            auth: AgentAuth::ApiKey {
                secret_name: "bedrock-api-key".into(),
                secret_key: "api-key".into(),
            },
            ..AgentJobConfig::default()
        };
        let (env, init, volumes, mounts) = agent_auth(&config, "agent:test").unwrap();
        assert!(init.is_none());
        assert_eq!(env[0].name, "BEDROCK_API_KEY");
        assert!(volumes.is_empty());
        assert!(mounts.is_empty());
        assert_eq!(agent_args(&config, "investigate".into()), ["investigate"]);
    }

    #[test]
    fn bedrock_job_receives_native_runtime_configuration() {
        let mut investigation = Investigation::new(
            "test",
            InvestigationSpec {
                query: "investigate".to_owned(),
                questions: vec![],
            },
        );
        investigation.metadata.uid = Some("test-uid".to_owned());
        let config = AgentJobConfig {
            image: "bedrock-agent:test".to_owned(),
            provider: AgentProvider::Bedrock {
                region: "eu-central-1".into(),
                project_id: "proj_investigator".into(),
                api: Some(BedrockApi::ChatCompletions),
            },
            runtime: AgentRuntime::Bedrock,
            model: "qwen.qwen3-coder-next".into(),
            auth: AgentAuth::WorkloadIdentity,
            ..AgentJobConfig::default()
        };

        let pod = agent_job(
            &investigation,
            "test-agent".to_owned(),
            "investigate".to_owned(),
            &config,
        )
        .unwrap()
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
        let container = &pod.containers[0];
        let env = container.env.as_ref().unwrap();
        let value = |name: &str| {
            env.iter()
                .find(|item| item.name == name)
                .and_then(|item| item.value.as_deref())
        };

        assert_eq!(container.name, "agent");
        assert_eq!(
            container.args.as_deref(),
            Some(["investigate".to_owned()].as_slice())
        );
        assert_eq!(value("AWS_REGION"), Some("eu-central-1"));
        assert_eq!(
            value("BEDROCK_BASE_URL"),
            Some("https://bedrock-mantle.eu-central-1.api.aws/v1")
        );
        assert_eq!(value("BEDROCK_PROJECT_ID"), Some("proj_investigator"));
        assert_eq!(value("BEDROCK_API"), Some("chatCompletions"));
        assert_eq!(value("INVESTIGATOR_AGENT_RUNTIME"), Some("bedrock"));
    }

    #[test]
    fn agent_job_uses_global_scheduling() {
        let mut investigation = Investigation::new(
            "test",
            InvestigationSpec {
                query: "investigate".to_owned(),
                questions: vec![],
            },
        );
        investigation.metadata.uid = Some("test-uid".to_owned());
        let config = AgentJobConfig {
            image: "agent:test".to_owned(),
            runtime: AgentRuntime::Codex,
            service_account_name: "agent".to_owned(),
            model: "gpt-test".to_owned(),
            provider: AgentProvider::OpenAi,
            auth: AgentAuth::ApiKey {
                secret_name: "openai".into(),
                secret_key: "api-key".into(),
            },
            mcp_servers: vec![McpServer {
                name: "kubernetes".to_owned(),
                url: "http://kubernetes-mcp:8080/mcp".to_owned(),
            }],
            node_selector: BTreeMap::from([("workload".to_owned(), "agent".to_owned())]),
            affinity: Some(serde_json::from_value(json!({"nodeAffinity": {}})).unwrap()),
            tolerations: vec![
                serde_json::from_value(json!({"key": "agent", "operator": "Exists"})).unwrap(),
            ],
        };

        let pod = agent_job(
            &investigation,
            "test-agent".to_owned(),
            "investigate".to_owned(),
            &config,
        )
        .unwrap()
        .spec
        .unwrap()
        .template
        .spec
        .unwrap();
        assert_eq!(pod.node_selector.unwrap()["workload"], "agent");
        assert_eq!(pod.containers[0].image.as_deref(), Some("agent:test"));
        assert!(pod.affinity.unwrap().node_affinity.is_some());
        assert_eq!(pod.tolerations.unwrap()[0].key.as_deref(), Some("agent"));
        let mcp_servers = pod.containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|env| env.name == "INVESTIGATOR_MCP_SERVERS")
            .unwrap();
        assert_eq!(
            mcp_servers.value.as_deref(),
            Some("[{\"name\":\"kubernetes\",\"url\":\"http://kubernetes-mcp:8080/mcp\"}]")
        );
        assert_eq!(
            pod.containers[0].args.as_deref(),
            Some(
                [
                    "exec",
                    "--approve-for-me",
                    "--skip-git-repo-check",
                    "--output-last-message",
                    "/dev/termination-log",
                    "--model",
                    "gpt-test",
                    "investigate",
                ]
                .map(str::to_owned)
                .as_slice()
            )
        );
    }

    #[test]
    fn job_owner_must_match_current_investigation_uid() {
        let mut investigation = Investigation::new(
            "test",
            InvestigationSpec {
                query: "investigate".to_owned(),
                questions: vec![],
            },
        );
        investigation.metadata.uid = Some("old-uid".to_owned());
        let job = agent_job(
            &investigation,
            "test-agent".to_owned(),
            "investigate".to_owned(),
            &AgentJobConfig::default(),
        )
        .unwrap();
        assert!(job_is_owned_by(&job, &investigation));

        investigation.metadata.uid = Some("new-uid".to_owned());
        assert!(!job_is_owned_by(&job, &investigation));
    }

    #[test]
    fn selects_initial_then_follow_up_turns() {
        let investigation = Investigation::new(
            "test",
            InvestigationSpec {
                query: "investigate".to_owned(),
                questions: vec![],
            },
        );
        assert_eq!(
            next_turn(&investigation, &InvestigationStatus::default()),
            Some(0)
        );
        let status = InvestigationStatus {
            result: Some("done".to_owned()),
            ..Default::default()
        };
        assert_eq!(next_turn(&investigation, &status), None);
    }

    #[test]
    fn pod_result_reads_agent_termination_message() {
        let pod: Pod = serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "test-agent"},
            "spec": {"containers": [{"name": "agent", "image": "agent:test"}]},
            "status": {
                "containerStatuses": [{
                    "name": "agent",
                    "image": "agent:test",
                    "imageID": "agent:test",
                    "ready": false,
                    "restartCount": 0,
                    "state": {"terminated": {
                        "exitCode": 0,
                        "message": "Investigation complete.",
                        "reason": "Completed"
                    }}
                }]
            }
        }))
        .unwrap();

        assert_eq!(pod_result(&pod).as_deref(), Some("Investigation complete."));
    }
}
