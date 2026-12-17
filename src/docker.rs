use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use bollard::{
    models::{
        ContainerCreateBody, ContainerInspectResponse, ContainerSummary, EndpointSettings,
        HostConfig, NetworkConnectRequest, NetworkingConfig,
    },
    query_parameters::{
        CreateContainerOptions, CreateImageOptions, ListContainersOptions, PruneImagesOptions,
        RemoveContainerOptions, RemoveImageOptions, RenameContainerOptions, StartContainerOptions,
        StopContainerOptions,
    },
    Docker,
};
use futures_util::StreamExt;
use thiserror::Error;

use crate::policy::{ContainerFacts, ContainerPolicy, PolicyDecision, SkipReason};
use crate::{
    state::{StateError, StateJournal, Transaction, TransactionState},
    update::{health_is_acceptable, HealthPolicy, HealthStatus},
};

#[derive(Debug, Error)]
pub enum DockerError {
    #[error("Docker Engine is unavailable: {0}")]
    Api(#[from] bollard::errors::Error),
    #[error("Docker returned an invalid inspection response: {0}")]
    InvalidInspect(#[from] serde_json::Error),
    #[error("Docker did not return an image identity for '{0}'")]
    MissingImageIdentity(String),
    #[error("Docker update failed: {0}")]
    UpdateFailed(String),
    #[error("rollback failed: {0}")]
    RollbackFailed(String),
    #[error("Docker registry credentials: {0}")]
    Registry(#[from] crate::registry::RegistryError),
    #[error("state journal error: {0}")]
    State(#[from] StateError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSnapshot {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub labels: HashMap<String, String>,
    pub state: String,
    pub status: String,
    pub mounts_docker_socket: bool,
    pub network_mode: String,
    pub capabilities: Vec<String>,
}

pub struct RecreationConfig {
    pub config: ContainerCreateBody,
    pub extra_networks: Vec<(String, EndpointSettings)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateResult {
    pub container_name: String,
    pub state: TransactionState,
    pub target_image_id: String,
    pub changed: bool,
    pub skipped_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EvaluatedContainers {
    pub allowed: Vec<ContainerSnapshot>,
    pub self_container: Option<ContainerSnapshot>,
    pub skipped: Vec<(String, SkipReason)>,
}

#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub policy: ContainerPolicy,
    pub health_policy: HealthPolicy,
    pub stop_timeout: u64,
    pub health_timeout: u64,
    pub rollback_health_timeout: u64,
    pub pull: bool,
    pub cleanup_old_image: bool,
}

impl RecreationConfig {
    pub fn from_inspect(
        inspect: &ContainerInspectResponse,
        target_image: impl Into<String>,
    ) -> Result<Self, DockerError> {
        let value = serde_json::to_value(inspect)?;
        let config_value = value
            .get("Config")
            .cloned()
            .ok_or_else(|| DockerError::MissingImageIdentity("container config".into()))?;
        let mut config: ContainerCreateBody = serde_json::from_value(config_value)?;
        config.image = Some(target_image.into());
        if let Some(host_config) = value.get("HostConfig") {
            config.host_config = Some(serde_json::from_value(host_config.clone())?);
        }
        let network_mode = value
            .pointer("/HostConfig/NetworkMode")
            .and_then(|mode| mode.as_str())
            .unwrap_or_default();
        let skip_networking =
            matches!(network_mode, "host" | "none") || network_mode.starts_with("container:");
        let mut extra_networks = Vec::new();
        if !skip_networking {
            if let Some(networks) = value.pointer("/NetworkSettings/Networks") {
                let mut networks = networks.clone();
                if let Some(networks) = networks.as_object_mut() {
                    for endpoint in networks
                        .values_mut()
                        .filter_map(|value| value.as_object_mut())
                    {
                        for field in [
                            "NetworkID",
                            "EndpointID",
                            "Gateway",
                            "IPAddress",
                            "IPPrefixLen",
                            "IPv6Gateway",
                            "GlobalIPv6Address",
                            "GlobalIPv6PrefixLen",
                            "MacAddress",
                            "DNSNames",
                        ] {
                            endpoint.remove(field);
                        }
                    }
                }
                let endpoints: std::collections::HashMap<String, EndpointSettings> =
                    serde_json::from_value(networks)?;
                if !endpoints.is_empty() {
                    let mut sorted: Vec<(String, EndpointSettings)> =
                        endpoints.into_iter().collect();
                    sorted.sort_by(|a, b| a.0.cmp(&b.0));
                    let mut iter = sorted.into_iter();
                    if let Some((first_net, first_ep)) = iter.next() {
                        let mut primary = std::collections::HashMap::new();
                        primary.insert(first_net, first_ep);
                        config.networking_config = Some(NetworkingConfig {
                            endpoints_config: Some(primary),
                        });
                    }
                    extra_networks.extend(iter);
                }
            }
        }
        Ok(Self {
            config,
            extra_networks,
        })
    }
}

impl ContainerSnapshot {
    pub fn from_summary(summary: ContainerSummary) -> Option<Self> {
        let id = summary.id?;
        let name = summary
            .names
            .unwrap_or_default()
            .into_iter()
            .next()
            .map(|name| name.trim_start_matches('/').to_owned())?;
        Some(Self {
            id,
            name,
            image: summary.image.unwrap_or_default(),
            image_id: summary.image_id.unwrap_or_default(),
            labels: summary.labels.unwrap_or_default(),
            state: summary.state.map(|s| s.to_string()).unwrap_or_default(),
            status: summary.status.unwrap_or_default(),
            mounts_docker_socket: false,
            network_mode: String::new(),
            capabilities: Vec::new(),
        })
    }

    fn apply_inspect(
        &mut self,
        inspect: &ContainerInspectResponse,
    ) -> Result<(), serde_json::Error> {
        let value = serde_json::to_value(inspect)?;
        if let Some(name) = value.get("Name").and_then(|name| name.as_str()) {
            self.name = name.trim_start_matches('/').to_owned();
        }
        if let Some(image) = value.get("Image").and_then(|image| image.as_str()) {
            self.image_id = image.to_owned();
        }
        if let Some(labels) = value
            .pointer("/Config/Labels")
            .and_then(|labels| labels.as_object())
        {
            self.labels.extend(labels.iter().filter_map(|(key, value)| {
                value.as_str().map(|value| (key.clone(), value.to_owned()))
            }));
        }
        self.network_mode = value
            .pointer("/HostConfig/NetworkMode")
            .and_then(|mode| mode.as_str())
            .unwrap_or_default()
            .to_owned();
        self.capabilities = value
            .pointer("/HostConfig/CapAdd")
            .and_then(|caps| caps.as_array())
            .map(|caps| {
                caps.iter()
                    .filter_map(|cap| cap.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        self.mounts_docker_socket = value
            .get("Mounts")
            .and_then(|mounts| mounts.as_array())
            .map(|mounts| {
                mounts.iter().any(|mount| {
                    mount.get("Source").and_then(|source| source.as_str())
                        == Some("/var/run/docker.sock")
                        || mount
                            .get("Destination")
                            .and_then(|destination| destination.as_str())
                            == Some("/var/run/docker.sock")
                })
            })
            .unwrap_or(false);
        Ok(())
    }

    pub fn facts(&self) -> ContainerFacts {
        let image_and_name = format!("{} {}", self.name, self.image).to_ascii_lowercase();
        let image_name = self
            .image
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default();
        let compose_service_is_self = self
            .labels
            .get("com.docker.compose.service")
            .is_some_and(|service| service.eq_ignore_ascii_case("systower"));
        ContainerFacts {
            name: self.name.clone(),
            excluded_by_label: self
                .labels
                .get("systower.exclude")
                .is_some_and(|value| value.eq_ignore_ascii_case("true")),
            compose_managed: self.labels.contains_key("com.docker.compose.project")
                || self.labels.contains_key("com.docker.compose.service"),
            network_sensitive: image_and_name.contains("wireguard")
                || image_and_name.contains("tailscale")
                || image_and_name.contains("gluetun")
                || image_and_name.contains("pihole")
                || image_and_name.contains("adguard"),
            mounts_docker_socket: self.mounts_docker_socket,
            network_mode: self.network_mode.clone(),
            capabilities: self.capabilities.clone(),
            is_self: self.name.eq_ignore_ascii_case("systower")
                || compose_service_is_self
                || image_name.eq_ignore_ascii_case("systower"),
        }
    }
}

pub struct DockerEngine {
    client: Docker,
}

impl DockerEngine {
    pub async fn connect() -> Result<Self, DockerError> {
        let client = Docker::connect_with_local_defaults()?;
        client.ping().await?;
        Ok(Self { client })
    }

    pub async fn recover_interrupted(
        &self,
        journal: &StateJournal,
        rollback_health_timeout: u64,
    ) -> Result<(), DockerError> {
        for record in journal.interrupted()? {
            if record.state == TransactionState::Planned {
                continue;
            }
            let mut transaction = Transaction::from_record(record.clone());
            let inspected = self
                .client
                .inspect_container(&record.container_id, None)
                .await;
            let current_name = inspected.ok().and_then(|inspect| {
                serde_json::to_value(inspect)
                    .ok()?
                    .get("Name")
                    .and_then(|name| name.as_str())
                    .map(|name| name.trim_start_matches('/').to_owned())
            });
            let original_name = current_name
                .as_deref()
                .and_then(|name| name.strip_suffix("_systower_bak"))
                .or(current_name.as_deref())
                .map(str::to_owned);
            let Some(original_name) = original_name else {
                if transaction.record().state != TransactionState::RollingBack {
                    transition(&mut transaction, TransactionState::RollingBack, journal)?;
                }
                transition(&mut transaction, TransactionState::RollbackFailed, journal)?;
                continue;
            };
            let backup_name = format!("{original_name}_systower_bak");
            let backup_exists = self
                .client
                .inspect_container(&backup_name, None)
                .await
                .is_ok();
            if !backup_exists {
                if transaction.record().state == TransactionState::OriginalStopping
                    && current_name.as_deref() == Some(original_name.as_str())
                {
                    transition(&mut transaction, TransactionState::RollingBack, journal)?;
                    if let Err(error) = self
                        .restart_original_if_needed(&original_name, rollback_health_timeout)
                        .await
                    {
                        transition(&mut transaction, TransactionState::RollbackFailed, journal)?;
                        return Err(error);
                    }
                    transition(&mut transaction, TransactionState::RolledBack, journal)?;
                    continue;
                }
                if transaction.record().state == TransactionState::ImagePulled
                    && current_name.as_deref() == Some(original_name.as_str())
                {
                    transition(&mut transaction, TransactionState::RollingBack, journal)?;
                    transition(&mut transaction, TransactionState::RolledBack, journal)?;
                    continue;
                }
                if transaction.record().state != TransactionState::RollingBack {
                    transition(&mut transaction, TransactionState::RollingBack, journal)?;
                }
                transition(&mut transaction, TransactionState::RollbackFailed, journal)?;
                continue;
            }
            let _ = self
                .client
                .remove_container(
                    &original_name,
                    Some(RemoveContainerOptions {
                        force: true,
                        link: false,
                        v: false,
                    }),
                )
                .await;
            if transaction.record().state != TransactionState::RollingBack {
                transition(&mut transaction, TransactionState::RollingBack, journal)?;
            }
            if let Err(error) = self
                .client
                .rename_container(
                    &backup_name,
                    RenameContainerOptions {
                        name: original_name.clone(),
                    },
                )
                .await
            {
                transition(&mut transaction, TransactionState::RollbackFailed, journal)?;
                return Err(DockerError::RollbackFailed(error.to_string()));
            }
            if let Err(error) = self
                .client
                .start_container(&original_name, None::<StartContainerOptions>)
                .await
            {
                transition(&mut transaction, TransactionState::RollbackFailed, journal)?;
                return Err(DockerError::RollbackFailed(error.to_string()));
            }
            if let Err(error) = self
                .wait_for_health(
                    &original_name,
                    rollback_health_timeout,
                    HealthPolicy {
                        allow_no_healthcheck: true,
                        stability_seconds: 5,
                    },
                )
                .await
            {
                transition(&mut transaction, TransactionState::RollbackFailed, journal)?;
                return Err(DockerError::RollbackFailed(error));
            }
            transition(&mut transaction, TransactionState::RolledBack, journal)?;
        }
        Ok(())
    }

    pub async fn list_evaluated(
        &self,
        policy: &ContainerPolicy,
    ) -> Result<EvaluatedContainers, DockerError> {
        let summaries = self
            .client
            .list_containers(Some(ListContainersOptions {
                all: false,
                ..Default::default()
            }))
            .await?;
        let mut allowed = Vec::new();
        let mut self_container = None;
        let mut skipped = Vec::new();
        for summary in summaries {
            let Some(mut container) = ContainerSnapshot::from_summary(summary) else {
                continue;
            };
            let inspect = self.client.inspect_container(&container.id, None).await?;
            container.apply_inspect(&inspect)?;
            let facts = container.facts();
            if facts.is_self && !facts.excluded_by_label {
                self_container = Some(container);
                continue;
            }
            match policy.evaluate(&facts) {
                PolicyDecision::Allowed => allowed.push(container),
                PolicyDecision::Skipped(reason) => skipped.push((container.name, reason)),
            }
        }
        Ok(EvaluatedContainers {
            allowed,
            self_container,
            skipped,
        })
    }

    pub async fn list_allowed(
        &self,
        policy: &ContainerPolicy,
    ) -> Result<Vec<ContainerSnapshot>, DockerError> {
        Ok(self.list_evaluated(policy).await?.allowed)
    }

    pub async fn list_allowed_with_self(
        &self,
        policy: &ContainerPolicy,
        include_self: bool,
    ) -> Result<Vec<ContainerSnapshot>, DockerError> {
        let mut evaluated = self.list_evaluated(policy).await?;
        if include_self {
            if let Some(self_container) = evaluated.self_container {
                evaluated.allowed.push(self_container);
            }
        }
        Ok(evaluated.allowed)
    }

    pub async fn pull_image(&self, image: &str) -> Result<String, DockerError> {
        let image = image.trim();
        if image.is_empty() {
            return Err(DockerError::MissingImageIdentity(image.to_owned()));
        }
        // Docker Engine's POST /images/create pulls *all* tags when neither fromImage nor tag specifies one.
        let image = normalize_pull_image(image);
        let options = CreateImageOptions {
            from_image: Some(image.clone()),
            ..Default::default()
        };
        let credentials = crate::registry::credentials_for_image(&image)?;
        let mut stream = self.client.create_image(Some(options), None, credentials);
        while let Some(result) = stream.next().await {
            result?;
        }
        let inspected = self.client.inspect_image(&image).await?;
        let value = serde_json::to_value(inspected)?;
        let identity = value
            .get("Id")
            .and_then(|id| id.as_str())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| DockerError::MissingImageIdentity(image))?;
        Ok(identity.to_owned())
    }

    pub async fn prune_images(
        &self,
        prune_all: bool,
        until: Option<&str>,
    ) -> Result<u64, DockerError> {
        let mut filters = HashMap::new();
        filters.insert("dangling".to_owned(), vec![(!prune_all).to_string()]);
        if let Some(until) = until.filter(|value| !value.is_empty()) {
            filters.insert("until".to_owned(), vec![until.to_owned()]);
        }
        let result = self
            .client
            .prune_images(Some(PruneImagesOptions {
                filters: Some(filters),
            }))
            .await?;
        Ok(result.space_reclaimed.unwrap_or(0).max(0) as u64)
    }

    pub async fn recreation_config(
        &self,
        container_id: &str,
        target_image: impl Into<String>,
    ) -> Result<RecreationConfig, DockerError> {
        let inspect = self.client.inspect_container(container_id, None).await?;
        RecreationConfig::from_inspect(&inspect, target_image)
    }

    async fn inspect_image_identity(&self, image: &str) -> Result<String, DockerError> {
        let inspected = self.client.inspect_image(image).await?;
        let value = serde_json::to_value(inspected)?;
        value
            .get("Id")
            .and_then(|id| id.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| DockerError::MissingImageIdentity(image.to_owned()))
    }

    pub async fn update_container(
        &self,
        container_id: &str,
        target_image: &str,
        journal: &StateJournal,
        options: UpdateOptions,
    ) -> Result<UpdateResult, DockerError> {
        let inspect = self.client.inspect_container(container_id, None).await?;
        let value = serde_json::to_value(&inspect)?;
        let name = value
            .get("Name")
            .and_then(|name| name.as_str())
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_owned();
        if name.is_empty() {
            return Err(DockerError::UpdateFailed("container has no name".into()));
        }
        // Even direct CLI updates must obey the exact daemon safety policy.
        let mut snapshot = ContainerSnapshot {
            id: container_id.to_owned(),
            name: name.clone(),
            image: value
                .pointer("/Config/Image")
                .and_then(|image| image.as_str())
                .unwrap_or_default()
                .to_owned(),
            image_id: String::new(),
            labels: HashMap::new(),
            state: String::new(),
            status: String::new(),
            mounts_docker_socket: false,
            network_mode: String::new(),
            capabilities: Vec::new(),
        };
        snapshot.apply_inspect(&inspect)?;
        if !options.policy.allows(&snapshot.facts()) {
            return Err(DockerError::UpdateFailed(format!(
                "container '{name}' is excluded or unsupported by the safe standalone updater"
            )));
        }
        if !value
            .pointer("/State/Running")
            .and_then(|running| running.as_bool())
            .unwrap_or(false)
        {
            return Err(DockerError::UpdateFailed(
                "stopped containers cannot be updated".into(),
            ));
        }
        ensure_volume_mounts_are_reused(&value)?;
        if value
            .pointer("/HostConfig/AutoRemove")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            return Err(DockerError::UpdateFailed(
                "containers with AutoRemove=true cannot be safely rolled back".into(),
            ));
        }
        let old_image_id = value
            .get("Image")
            .and_then(|image| image.as_str())
            .unwrap_or_default()
            .to_owned();
        if options.pull && self.is_unpullable_image(target_image, &old_image_id).await {
            return Ok(UpdateResult {
                container_name: name,
                state: TransactionState::Committed,
                target_image_id: old_image_id,
                changed: false,
                skipped_reason: Some(
                    "local-only or digest-pinned image without registry tag".into(),
                ),
            });
        }
        let target_image_id = if options.pull {
            self.pull_image(target_image).await?
        } else {
            self.inspect_image_identity(target_image).await?
        };
        if target_image_id == old_image_id {
            return Ok(UpdateResult {
                container_name: name,
                state: TransactionState::Committed,
                target_image_id,
                changed: false,
                skipped_reason: None,
            });
        }

        // Refuse a guaranteed health failure before stopping the original.
        if !options.health_policy.allow_no_healthcheck && !has_effective_healthcheck(&value) {
            return Err(DockerError::UpdateFailed(format!(
                "container '{name}' has no usable Docker healthcheck; refusing to stop it"
            )));
        }

        let transaction_id = format!(
            "tx-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| DockerError::UpdateFailed(error.to_string()))?
                .as_nanos()
        );
        let mut transaction = Transaction::new(
            transaction_id,
            container_id.to_owned(),
            target_image.to_owned(),
        );
        journal.append(transaction.record())?;
        transition(&mut transaction, TransactionState::ImagePulled, journal)?;
        let recreation = RecreationConfig::from_inspect(&inspect, target_image)?;
        let backup_name = format!("{name}_systower_bak");
        if self
            .client
            .inspect_container(&backup_name, None)
            .await
            .is_ok()
        {
            return Err(DockerError::UpdateFailed(format!(
                "backup container '{backup_name}' already exists"
            )));
        }

        transition(
            &mut transaction,
            TransactionState::OriginalStopping,
            journal,
        )?;
        if let Err(error) = self
            .client
            .stop_container(
                container_id,
                Some(StopContainerOptions {
                    t: Some(options.stop_timeout as i32),
                    ..Default::default()
                }),
            )
            .await
        {
            return self
                .abort_before_backup(
                    &name,
                    &mut transaction,
                    journal,
                    format!("stop failed: {error}"),
                    options.rollback_health_timeout,
                )
                .await;
        }
        if let Err(error) = self
            .client
            .rename_container(
                container_id,
                RenameContainerOptions {
                    name: backup_name.clone(),
                },
            )
            .await
        {
            return self
                .abort_before_backup(
                    &name,
                    &mut transaction,
                    journal,
                    format!("rename failed: {error}"),
                    options.rollback_health_timeout,
                )
                .await;
        }
        transition(&mut transaction, TransactionState::BackupCreated, journal)?;

        let created_id = match self.create_and_connect_container(&name, recreation).await {
            Ok(id) => id,
            Err(error) => {
                return self
                    .rollback_after_failure(
                        &name,
                        &backup_name,
                        &mut transaction,
                        journal,
                        format!("container creation failed: {error}"),
                        options.rollback_health_timeout,
                    )
                    .await;
            }
        };
        transition(
            &mut transaction,
            TransactionState::ReplacementStarted,
            journal,
        )?;
        if let Err(error) = self
            .client
            .start_container(&created_id, None::<StartContainerOptions>)
            .await
        {
            return self
                .rollback_after_failure(
                    &name,
                    &backup_name,
                    &mut transaction,
                    journal,
                    format!("replacement start failed: {error}"),
                    options.rollback_health_timeout,
                )
                .await;
        }
        transition(&mut transaction, TransactionState::HealthChecking, journal)?;
        if let Err(error) = self
            .wait_for_health(&name, options.health_timeout, options.health_policy)
            .await
        {
            return self
                .rollback_after_failure(
                    &name,
                    &backup_name,
                    &mut transaction,
                    journal,
                    error,
                    options.rollback_health_timeout,
                )
                .await;
        }
        self.client
            .remove_container(
                &backup_name,
                Some(RemoveContainerOptions {
                    force: true,
                    link: false,
                    v: false,
                }),
            )
            .await?;
        if options.cleanup_old_image {
            if let Err(error) = self
                .client
                .remove_image(
                    &old_image_id,
                    Some(RemoveImageOptions {
                        force: false,
                        noprune: true,
                        ..Default::default()
                    }),
                    None,
                )
                .await
            {
                tracing::warn!(image = %old_image_id, %error, "old image retention cleanup skipped");
            }
        }
        transition(&mut transaction, TransactionState::Committed, journal)?;
        Ok(UpdateResult {
            container_name: name,
            state: transaction.record().state.clone(),
            target_image_id,
            changed: true,
            skipped_reason: None,
        })
    }

    async fn is_unpullable_image(&self, target_image: &str, current_image_id: &str) -> bool {
        if target_image.starts_with("sha256:") {
            return true;
        }
        let Ok(inspected) = self.client.inspect_image(current_image_id).await else {
            return false;
        };
        let has_no_digests = inspected
            .repo_digests
            .is_some_and(|digests| digests.is_empty());
        has_no_digests && (!target_image.contains('/') || target_image.ends_with(":local"))
    }

    async fn create_and_connect_container(
        &self,
        name: &str,
        recreation: RecreationConfig,
    ) -> Result<String, DockerError> {
        let created = self
            .client
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(name.to_owned()),
                    ..Default::default()
                }),
                recreation.config,
            )
            .await?;
        for (network, endpoint_config) in recreation.extra_networks {
            self.client
                .connect_network(
                    &network,
                    NetworkConnectRequest {
                        container: created.id.clone(),
                        endpoint_config: Some(endpoint_config),
                    },
                )
                .await?;
        }
        Ok(created.id)
    }

    /// Pull the latest image for `self_container` and, if changed, launch a short-lived
    /// helper container from the new image to perform `docker self-replace`.
    pub async fn schedule_self_update(
        &self,
        self_container: &ContainerSnapshot,
        stop_timeout: u64,
        health_timeout: u64,
    ) -> Result<bool, DockerError> {
        if self
            .is_unpullable_image(&self_container.image, &self_container.image_id)
            .await
        {
            return Ok(false);
        }
        let target_image_id = self.pull_image(&self_container.image).await?;
        if target_image_id == self_container.image_id {
            return Ok(false);
        }
        let helper_name = format!("{}_systower_updater", self_container.name);
        let _ = self
            .client
            .remove_container(
                &helper_name,
                Some(RemoveContainerOptions {
                    force: true,
                    link: false,
                    v: false,
                }),
            )
            .await;
        let helper_config = ContainerCreateBody {
            image: Some(target_image_id),
            cmd: Some(vec![
                "docker".into(),
                "self-replace".into(),
                "--container".into(),
                self_container.name.clone(),
                "--image".into(),
                self_container.image.clone(),
                "--stop-timeout".into(),
                stop_timeout.to_string(),
                "--health-timeout".into(),
                health_timeout.to_string(),
            ]),
            host_config: Some(HostConfig {
                binds: Some(vec!["/var/run/docker.sock:/var/run/docker.sock".into()]),
                auto_remove: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created = self
            .client
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(helper_name),
                    ..Default::default()
                }),
                helper_config,
            )
            .await?;
        self.client
            .start_container(&created.id, None::<StartContainerOptions>)
            .await?;
        Ok(true)
    }

    pub async fn self_replace(
        &self,
        container_name: &str,
        target_image: &str,
        stop_timeout: u64,
        health_timeout: u64,
    ) -> Result<(), DockerError> {
        // Wait briefly for the previous Systower instance to exit and release its lock.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let inspect = self.client.inspect_container(container_name, None).await?;
            let running = serde_json::to_value(&inspect)?
                .pointer("/State/Running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !running {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = self
                    .client
                    .stop_container(
                        container_name,
                        Some(StopContainerOptions {
                            t: Some(stop_timeout as i32),
                            ..Default::default()
                        }),
                    )
                    .await;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        let inspect = self.client.inspect_container(container_name, None).await?;
        let old_image_id = inspect.image.clone().unwrap_or_default();
        let recreation = RecreationConfig::from_inspect(&inspect, target_image)?;
        let backup_name = format!("{container_name}_systower_bak");
        let _ = self
            .client
            .remove_container(
                &backup_name,
                Some(RemoveContainerOptions {
                    force: true,
                    link: false,
                    v: false,
                }),
            )
            .await;
        self.client
            .rename_container(
                container_name,
                RenameContainerOptions {
                    name: backup_name.clone(),
                },
            )
            .await?;

        let replace_result: Result<(), DockerError> = async {
            let created_id = self
                .create_and_connect_container(container_name, recreation)
                .await?;
            self.client
                .start_container(&created_id, None::<StartContainerOptions>)
                .await?;
            self.wait_for_health(
                container_name,
                health_timeout,
                HealthPolicy {
                    allow_no_healthcheck: true,
                    stability_seconds: 5,
                },
            )
            .await
            .map_err(DockerError::UpdateFailed)?;
            Ok(())
        }
        .await;

        if let Err(error) = replace_result {
            let _ = self
                .client
                .remove_container(
                    container_name,
                    Some(RemoveContainerOptions {
                        force: true,
                        link: false,
                        v: false,
                    }),
                )
                .await;
            self.client
                .rename_container(
                    &backup_name,
                    RenameContainerOptions {
                        name: container_name.to_owned(),
                    },
                )
                .await?;
            self.client
                .start_container(container_name, None::<StartContainerOptions>)
                .await?;
            return Err(error);
        }

        let _ = self
            .client
            .remove_container(
                &backup_name,
                Some(RemoveContainerOptions {
                    force: true,
                    link: false,
                    v: false,
                }),
            )
            .await;
        if !old_image_id.is_empty() {
            let _ = self
                .client
                .remove_image(
                    &old_image_id,
                    Some(RemoveImageOptions {
                        force: false,
                        noprune: true,
                        ..Default::default()
                    }),
                    None,
                )
                .await;
        }
        Ok(())
    }

    async fn restart_original_if_needed(
        &self,
        container: &str,
        timeout: u64,
    ) -> Result<(), DockerError> {
        let inspect = self.client.inspect_container(container, None).await?;
        let running = serde_json::to_value(inspect)?
            .pointer("/State/Running")
            .and_then(|running| running.as_bool())
            .unwrap_or(false);
        if !running {
            self.client
                .start_container(container, None::<StartContainerOptions>)
                .await?;
        }
        self.wait_for_health(
            container,
            timeout,
            HealthPolicy {
                allow_no_healthcheck: true,
                stability_seconds: 5,
            },
        )
        .await
        .map_err(DockerError::RollbackFailed)
    }

    async fn abort_before_backup(
        &self,
        container: &str,
        transaction: &mut Transaction,
        journal: &StateJournal,
        reason: String,
        timeout: u64,
    ) -> Result<UpdateResult, DockerError> {
        transition(transaction, TransactionState::RollingBack, journal)?;
        if let Err(error) = self.restart_original_if_needed(container, timeout).await {
            transition(transaction, TransactionState::RollbackFailed, journal)?;
            return Err(DockerError::RollbackFailed(format!(
                "{reason}; original container restoration failed: {error}"
            )));
        }
        transition(transaction, TransactionState::RolledBack, journal)?;
        Err(DockerError::UpdateFailed(format!(
            "{reason}; original container restored and verified"
        )))
    }

    async fn wait_for_health(
        &self,
        container: &str,
        timeout: u64,
        policy: HealthPolicy,
    ) -> Result<(), String> {
        let started = tokio::time::Instant::now();
        loop {
            let inspect = self
                .client
                .inspect_container(container, None)
                .await
                .map_err(|error| error.to_string())?;
            let value = serde_json::to_value(inspect).map_err(|error| error.to_string())?;
            let state = value
                .pointer("/State/Status")
                .and_then(|status| status.as_str())
                .unwrap_or("missing");
            let health = value
                .pointer("/State/Health/Status")
                .and_then(|status| status.as_str());
            let status = match (state, health) {
                ("running", Some("healthy")) => HealthStatus::Healthy,
                ("running", Some("starting")) => HealthStatus::Starting,
                ("running", Some("unhealthy")) => HealthStatus::Unhealthy,
                ("running", None) => HealthStatus::Running,
                ("exited", _) | ("dead", _) => HealthStatus::Exited,
                _ => HealthStatus::Missing,
            };
            let restart_count = value
                .pointer("/RestartCount")
                .and_then(|count| count.as_u64())
                .unwrap_or(0);
            let has_healthcheck = value
                .pointer("/Config/Healthcheck")
                .is_some_and(|health| !health.is_null());
            if health_is_acceptable(
                status,
                has_healthcheck,
                restart_count,
                started.elapsed().as_secs(),
                policy,
            ) {
                return Ok(());
            }
            if started.elapsed().as_secs() >= timeout
                || matches!(
                    status,
                    HealthStatus::Unhealthy | HealthStatus::Exited | HealthStatus::Missing
                )
            {
                return Err(format!("health check failed with state '{state}'"));
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    async fn rollback_after_failure(
        &self,
        name: &str,
        backup_name: &str,
        transaction: &mut Transaction,
        journal: &StateJournal,
        reason: String,
        rollback_health_timeout: u64,
    ) -> Result<UpdateResult, DockerError> {
        transition(transaction, TransactionState::RollingBack, journal)?;
        let _ = self
            .client
            .remove_container(
                name,
                Some(RemoveContainerOptions {
                    force: true,
                    link: false,
                    v: false,
                }),
            )
            .await;
        if let Err(error) = self
            .client
            .rename_container(
                backup_name,
                RenameContainerOptions {
                    name: name.to_owned(),
                },
            )
            .await
        {
            transition(transaction, TransactionState::RollbackFailed, journal)?;
            return Err(DockerError::RollbackFailed(format!(
                "{reason}; rename failed: {error}"
            )));
        }
        if let Err(error) = self
            .client
            .start_container(name, None::<StartContainerOptions>)
            .await
        {
            transition(transaction, TransactionState::RollbackFailed, journal)?;
            return Err(DockerError::RollbackFailed(format!(
                "{reason}; restore start failed: {error}"
            )));
        }
        if let Err(error) = self
            .wait_for_health(
                name,
                rollback_health_timeout,
                HealthPolicy {
                    allow_no_healthcheck: true,
                    stability_seconds: 5,
                },
            )
            .await
        {
            transition(transaction, TransactionState::RollbackFailed, journal)?;
            return Err(DockerError::RollbackFailed(format!("{reason}; {error}")));
        }
        transition(transaction, TransactionState::RolledBack, journal)?;
        Err(DockerError::UpdateFailed(format!(
            "{reason}; rollback verified"
        )))
    }
}

// Reject implicit/anonymous volume recreation when the original volume
// cannot be proven to be explicitly reused by the inspected configuration.
fn ensure_volume_mounts_are_reused(inspect: &serde_json::Value) -> Result<(), DockerError> {
    let Some(mounts) = inspect.get("Mounts").and_then(|mounts| mounts.as_array()) else {
        return Ok(());
    };
    for mount in mounts {
        if mount.get("Type").and_then(|value| value.as_str()) != Some("volume") {
            continue;
        }
        let name = mount
            .get("Name")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let destination = mount
            .get("Destination")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let bind_match = inspect
            .pointer("/HostConfig/Binds")
            .and_then(|binds| binds.as_array())
            .is_some_and(|binds| {
                binds.iter().filter_map(|value| value.as_str()).any(|bind| {
                    let mut parts = bind.splitn(3, ':');
                    parts.next() == Some(name) && parts.next() == Some(destination)
                })
            });
        let mount_match = inspect
            .pointer("/HostConfig/Mounts")
            .and_then(|mounts| mounts.as_array())
            .is_some_and(|mounts| {
                mounts.iter().any(|configured| {
                    configured.get("Type").and_then(|value| value.as_str()) == Some("volume")
                        && configured.get("Source").and_then(|value| value.as_str()) == Some(name)
                        && configured.get("Target").and_then(|value| value.as_str())
                            == Some(destination)
                })
            });
        if name.is_empty() || destination.is_empty() || !(bind_match || mount_match) {
            return Err(DockerError::UpdateFailed(format!(
                "volume at '{destination}' cannot be proven reusable; update refused to protect data"
            )));
        }
    }
    Ok(())
}

fn has_effective_healthcheck(inspect: &serde_json::Value) -> bool {
    inspect
        .pointer("/Config/Healthcheck/Test")
        .and_then(|test| test.as_array())
        .and_then(|test| test.first())
        .and_then(|cmd| cmd.as_str())
        .is_some_and(|cmd| cmd != "NONE")
}

fn transition(
    transaction: &mut Transaction,
    state: TransactionState,
    journal: &StateJournal,
) -> Result<(), DockerError> {
    transaction.transition(state)?;
    journal.append(transaction.record())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_becomes_safe_snapshot_and_policy_facts() {
        let summary = ContainerSummary {
            id: Some("abc123".into()),
            names: Some(vec!["/api".into()]),
            image: Some("example/api:latest".into()),
            image_id: Some("sha256:old".into()),
            labels: Some(HashMap::from([("systower.exclude".into(), "true".into())])),
            state: Some(bollard::models::ContainerSummaryStateEnum::RUNNING),
            status: Some("Up 2 minutes".into()),
            ..Default::default()
        };
        let snapshot = ContainerSnapshot::from_summary(summary).unwrap();
        assert_eq!(snapshot.name, "api");
        assert_eq!(snapshot.image_id, "sha256:old");
        assert!(snapshot.facts().excluded_by_label);
    }

    #[test]
    fn summary_without_id_cannot_be_updated() {
        let summary = ContainerSummary {
            names: Some(vec!["/missing-id".into()]),
            ..Default::default()
        };
        assert!(ContainerSnapshot::from_summary(summary).is_none());
    }

    #[test]
    fn similarly_named_container_is_not_mistaken_for_systower() {
        let summary = ContainerSummary {
            id: Some("abc123".into()),
            names: Some(vec!["/systower-v2-test".into()]),
            image: Some("alpine:3.20".into()),
            ..Default::default()
        };
        let snapshot = ContainerSnapshot::from_summary(summary).unwrap();
        assert!(!snapshot.facts().is_self);
    }

    #[test]
    fn recreation_config_drops_runtime_network_identity_but_keeps_compose_aliases() {
        let inspect: ContainerInspectResponse = serde_json::from_value(serde_json::json!({
            "Config": {},
            "HostConfig": {},
            "NetworkSettings": {
                "Networks": {
                    "app_default": {
                        "Aliases": ["api", "backend"],
                        "IPAddress": "172.20.0.4",
                        "NetworkID": "network-id",
                        "EndpointID": "endpoint-id"
                    }
                }
            }
        }))
        .unwrap();
        let recreation = RecreationConfig::from_inspect(&inspect, "example/api:v2").unwrap();
        let endpoints = recreation
            .config
            .networking_config
            .unwrap()
            .endpoints_config
            .unwrap();
        let endpoint = serde_json::to_value(endpoints.get("app_default").unwrap()).unwrap();
        assert_eq!(endpoint["Aliases"], serde_json::json!(["api", "backend"]));
        assert!(endpoint.get("IPAddress").is_none());
        assert!(endpoint.get("NetworkID").is_none());
        assert!(endpoint.get("EndpointID").is_none());
    }

    #[test]
    fn rejects_anonymous_volumes_without_explicit_reuse() {
        let inspect = serde_json::json!({
            "Mounts": [{"Type": "volume", "Name": "generated-id", "Destination": "/data"}],
            "HostConfig": {"Binds": [], "Mounts": []}
        });
        assert!(ensure_volume_mounts_are_reused(&inspect).is_err());
    }

    #[test]
    fn accepts_explicit_named_volume_binding() {
        let inspect = serde_json::json!({
            "Mounts": [{"Type": "volume", "Name": "data", "Destination": "/data"}],
            "HostConfig": {"Binds": ["data:/data:rw"]}
        });
        assert!(ensure_volume_mounts_are_reused(&inspect).is_ok());
    }

    #[test]
    fn preflight_requires_effective_healthcheck() {
        assert!(!has_effective_healthcheck(
            &serde_json::json!({"Config": {}})
        ));
        assert!(!has_effective_healthcheck(&serde_json::json!({
            "Config": {"Healthcheck": {"Test": ["NONE"]}}
        })));
        assert!(has_effective_healthcheck(&serde_json::json!({
            "Config": {"Healthcheck": {"Test": ["CMD", "true"]}}
        })));
    }

    #[test]
    fn recreation_splits_multi_network_endpoints_and_skips_host_mode() {
        let multi: ContainerInspectResponse = serde_json::from_value(serde_json::json!({
            "Config": {},
            "HostConfig": {"NetworkMode": "net_a"},
            "NetworkSettings": {
                "Networks": {
                    "net_b": {"Aliases": ["web"], "DNSNames": ["web"]},
                    "net_a": {"Aliases": ["api"]}
                }
            }
        }))
        .unwrap();
        let rec = RecreationConfig::from_inspect(&multi, "example/api:v2").unwrap();
        let primary = rec
            .config
            .networking_config
            .unwrap()
            .endpoints_config
            .unwrap();
        assert_eq!(primary.len(), 1);
        assert!(primary.contains_key("net_a"));
        assert_eq!(rec.extra_networks.len(), 1);
        assert_eq!(rec.extra_networks[0].0, "net_b");

        let host_net: ContainerInspectResponse = serde_json::from_value(serde_json::json!({
            "Config": {},
            "HostConfig": {"NetworkMode": "host"},
            "NetworkSettings": {"Networks": {"host": {}}}
        }))
        .unwrap();
        let rec_host = RecreationConfig::from_inspect(&host_net, "example/dns:v2").unwrap();
        assert!(rec_host.config.networking_config.is_none());
        assert!(rec_host.extra_networks.is_empty());
    }

    #[test]
    fn normalize_pull_image_defaults_untagged_references_to_latest() {
        assert_eq!(
            normalize_pull_image("ghcr.io/maelmoreau21/jellytrack"),
            "ghcr.io/maelmoreau21/jellytrack:latest"
        );
        assert_eq!(normalize_pull_image("nginx"), "nginx:latest");
        assert_eq!(
            normalize_pull_image("localhost:5000/team/api"),
            "localhost:5000/team/api:latest"
        );
        assert_eq!(
            normalize_pull_image("ghcr.io/maelmoreau21/jellytrack:unstable"),
            "ghcr.io/maelmoreau21/jellytrack:unstable"
        );
        assert_eq!(
            normalize_pull_image("localhost:5000/team/api:v2"),
            "localhost:5000/team/api:v2"
        );
        assert_eq!(
            normalize_pull_image("ghcr.io/maelmoreau21/jellytrack@sha256:abcdef"),
            "ghcr.io/maelmoreau21/jellytrack@sha256:abcdef"
        );
    }
}

/// Ensure untagged image references default to `:latest` so Docker Engine does not pull all tags.
fn normalize_pull_image(image: &str) -> String {
    if image.contains('@') {
        return image.to_owned();
    }
    let last_segment = image.rsplit('/').next().unwrap_or(image);
    if last_segment.contains(':') {
        image.to_owned()
    } else {
        format!("{image}:latest")
    }
}
