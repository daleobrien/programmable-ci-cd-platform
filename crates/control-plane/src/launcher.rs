//! Starting a machine for a job, and making sure that it goes away.
//!
//! A machine ends in any of three ways: the job's state machine terminates
//! it, it shuts itself down (when its program ends, or a timer goes off), or
//! the waker finds that its job is over.

use aws_sdk_ec2::error::ProvideErrorMetadata;
use aws_sdk_ec2::types::{
    BlockDeviceMapping, EbsBlockDevice, Filter, InstanceMarketOptionsRequest, InstanceType,
    LaunchTemplateSpecification, MarketType, ResourceType, Tag, TagSpecification, VolumeType,
};
use pipeline_ir::{Arch, Capacity, Id, Job};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::machines::{Machine, choose};
use crate::{Image, JobStatus, Machines, Platform, Result, aws, hash, secret};

/// After a job's own limit: for starting, and moving files in and out.
pub const SPARE_SECONDS: u64 = 1800;

/// What the image and toolchains take.
const SYSTEM_GIB: u64 = 20;

/// Ways that one kind of machine can be refused when another might not be.
const TRY_ANOTHER: [&str; 8] = [
    "InsufficientInstanceCapacity",
    "InsufficientFreeAddressesInSubnet",
    "InstanceLimitExceeded",
    "MaxSpotInstanceCountExceeded",
    "SpotMaxPriceTooLow",
    "Unsupported",
    "UnfulfillableCapacity",
    "VcpuLimitExceeded",
];

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Launch {
        run: String,
        job: Id,
        attempt: u64,
        /// For the machine's worker to answer, through us.
        task_token: String,
    },
    Terminate {
        run: String,
        job: Id,
    },
}

pub async fn handle(platform: &Platform, event: Value) -> Result<Value> {
    match serde_json::from_value(event)? {
        Event::Launch {
            run,
            job,
            attempt,
            task_token,
        } => launch(platform, &run, &job, attempt, &task_token).await?,
        Event::Terminate { run, job } => {
            let mut found = instances(platform, Some((&run, &job))).await?;
            // It may not be in the list yet if it has only just started.
            let known = platform.job(&run, &job).await?;
            found.extend(known.and_then(|j| j.instance).map(|id| Found {
                id,
                run: run.clone(),
                job: job.to_string(),
                ..Found::default()
            }));
            terminate(platform, found).await?;
        }
    }
    Ok(Value::Null)
}

async fn launch(
    platform: &Platform,
    run: &str,
    id: &Id,
    attempt: u64,
    task_token: &str,
) -> Result<()> {
    let settings = platform.settings.machines.as_ref();
    let settings = settings.ok_or("the launcher has no settings for machines")?;
    let new = secret()?;
    let waiting = platform
        .await_worker(run, id, attempt, task_token, &new)
        .await?;
    let Some(waiting) = waiting else {
        return Err(format!("attempt {attempt} at job '{id}' is over").into());
    };
    // An earlier try may have worked after all, but not got to say so.
    if waiting.status == JobStatus::Running || waiting.instance.is_some() {
        return Ok(());
    }
    // Its run was cancelled, so it needs no machine. The recorder knows why.
    if waiting.stopping {
        let outcome = json!({ "status": "failed", "reason": "it was stopped" });
        let send = platform.sfn.send_task_success().task_token(task_token);
        send.output(outcome.to_string()).send().await.map_err(aws)?;
        return Ok(());
    }
    let number = attempt.to_string();
    let mut there = instances(platform, Some((run, id))).await?.into_iter();
    if let Some(f) = there.find(|f| f.attempt == number) {
        return platform
            .launched(run, id, &f.id, &f.kind, &f.market, &f.image)
            .await;
    }
    let secret = waiting.launch_secret.ok_or("the job has no secret")?;
    let (found, _) = platform.run(run).await?.ok_or("the run has gone")?;
    let pipeline = platform.load_pipeline(&found.digest).await?;
    let job = &pipeline.jobs[id];

    let mut refused = Vec::new();
    let markets: &[bool] = match job.capacity {
        Capacity::SpotPreferred => &[true, false],
        Capacity::OnDemand => &[false],
    };
    let first = usize::from(hash(&[run, id.as_str()]).as_bytes()[0]);
    for &spot in markets {
        for machine in choose(job) {
            for n in 0..settings.subnets.len() {
                // Different jobs start with different zones.
                let subnet = &settings.subnets[(first + n) % settings.subnets.len()];
                let pass = format!("{run}.{id}.{secret}");
                let attempt = Attempt {
                    settings,
                    run,
                    id,
                    job,
                    machine: &machine,
                    subnet,
                    spot,
                    number: &number,
                    pass: &pass,
                };
                match attempt.start(platform).await? {
                    Ok(instance) => {
                        let (kind, market) = (&machine.kind, market(spot));
                        println!("{run} {id}: {instance}, {kind} {market}");
                        let image = &settings.image(&machine).ami;
                        return platform
                            .launched(run, id, &instance, kind, market, image)
                            .await;
                    }
                    Err(why) => refused.push(why),
                }
            }
        }
    }
    refused.dedup();
    Err(format!("AWS has no machine to give: {}", refused.join("; ")).into())
}

fn market(spot: bool) -> &'static str {
    if spot { "spot" } else { "on-demand" }
}

impl Machines {
    fn image(&self, machine: &Machine) -> &Image {
        match machine.arch {
            Arch::X86_64 => &self.x86_64,
            _ => &self.aarch64,
        }
    }
}

struct Attempt<'a> {
    settings: &'a Machines,
    run: &'a str,
    id: &'a Id,
    job: &'a Job,
    machine: &'a Machine,
    subnet: &'a str,
    spot: bool,
    number: &'a str,
    pass: &'a str,
}

impl Attempt<'_> {
    /// The instance, or why this one can't be had just now.
    async fn start(&self, platform: &Platform) -> Result<std::result::Result<String, String>> {
        let Self { settings, .. } = self;
        let image = settings.image(self.machine);
        let kind = &self.machine.kind;
        let market = market(self.spot);
        let script = self.script(image);
        let gib = self.job.requires.disk_bytes.div_ceil(1 << 30) + SYSTEM_GIB;
        let disk = EbsBlockDevice::builder()
            .volume_size(i32::try_from(gib)?)
            .volume_type(VolumeType::Gp3)
            .encrypted(true)
            .delete_on_termination(true);
        let disk = BlockDeviceMapping::builder()
            // Where Ubuntu's images have it.
            .device_name("/dev/sda1")
            .ebs(disk.build());
        let template = LaunchTemplateSpecification::builder()
            .launch_template_id(&settings.launch_template)
            .version("$Latest");
        let mut request = platform
            .ec2
            .run_instances()
            .launch_template(template.build())
            .image_id(&image.ami)
            .instance_type(InstanceType::from(kind.as_str()))
            .subnet_id(self.subnet)
            .block_device_mappings(disk.build())
            .user_data(aws_smithy_types::base64::encode(script))
            .min_count(1)
            .max_count(1)
            // Asked again, AWS gives the same machine rather than another.
            .client_token(&hash(&[self.pass, kind, self.subnet, market])[..64]);
        for of in [ResourceType::Instance, ResourceType::Volume] {
            let tags = [
                ("project", "pipe"),
                ("Name", &format!("pipe {}", self.id)),
                ("pipe:platform", &platform.settings.table),
                ("pipe:run", self.run),
                ("pipe:job", self.id.as_str()),
                ("pipe:attempt", self.number),
            ];
            let tags = tags.map(|(k, v)| Tag::builder().key(k).value(v).build());
            let tags = TagSpecification::builder().set_tags(Some(tags.into()));
            request = request.tag_specifications(tags.resource_type(of).build());
        }
        if self.spot {
            let market = InstanceMarketOptionsRequest::builder().market_type(MarketType::Spot);
            request = request.instance_market_options(market.build());
        }
        match request.send().await {
            Ok(started) => {
                let instance = started.instances().first().and_then(|i| i.instance_id());
                Ok(Ok(instance.ok_or("AWS started nothing")?.into()))
            }
            Err(e) => match e.code() {
                Some(code) if TRY_ANOTHER.contains(&code) => {
                    Ok(Err(format!("{kind} {market}: {code}")))
                }
                _ => Err(aws(e)),
            },
        }
    }

    /// What the machine does when it starts. Whatever goes wrong, it shuts
    /// down, and it terminates when it does.
    ///
    /// This is the same each time for one attempt, or AWS would take a repeat
    /// for a different request. So it has no link to the program, only a way
    /// to get one. The job can read all of this, by when the secret is spent.
    fn script(&self, image: &Image) -> String {
        let digest = image.worker.rsplit('-').next().unwrap_or_default();
        let minutes = (self.job.timeout_seconds + SPARE_SECONDS).div_ceil(60);
        let (url, pass) = (&self.settings.url, self.pass);
        format!(
            r#"#!/bin/bash
shutdown -h +{minutes}
trap 'shutdown -h now' EXIT
set -euo pipefail
install -d -o pipe -g pipe -m 700 /work
curl -fsSL --retry 20 --retry-delay 2 --retry-all-errors --max-time 120 \
  -H 'Authorization: Bearer {pass}' -o /usr/local/bin/pipe-worker '{url}/worker/program'
echo '{digest}  /usr/local/bin/pipe-worker' | sha256sum --check --quiet
chmod 755 /usr/local/bin/pipe-worker
cd /work
printf '%s' '{pass}' | runuser -u pipe -- env -i HOME=/home/pipe USER=pipe LOGNAME=pipe \
  SHELL=/bin/bash LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin RUSTUP_HOME=/opt/rustup \
  /usr/local/bin/pipe-worker --url '{url}' --state /work
"#
        )
    }
}

#[derive(Default)]
struct Found {
    id: String,
    run: String,
    job: String,
    attempt: String,
    kind: String,
    market: String,
    image: String,
}

/// This platform's machines that haven't been terminated: one job's, or all of them.
async fn instances(platform: &Platform, of: Option<(&str, &Id)>) -> Result<Vec<Found>> {
    let filter = |name: &str, values: &[&str]| {
        let values = values.iter().map(|v| v.to_string()).collect();
        let filter = Filter::builder().name(name).set_values(Some(values));
        filter.build()
    };
    let alive = ["pending", "running", "stopping", "stopped"];
    let mut describe = platform
        .ec2
        .describe_instances()
        .filters(filter("instance-state-name", &alive))
        .filters(filter("tag:pipe:platform", &[&platform.settings.table]));
    if let Some((run, job)) = of {
        describe = describe
            .filters(filter("tag:pipe:run", &[run]))
            .filters(filter("tag:pipe:job", &[job.as_str()]));
    }
    let mut pages = describe.into_paginator().items().send();
    let mut found = Vec::new();
    while let Some(reservation) = pages.next().await {
        for instance in reservation.map_err(aws)?.instances() {
            let tag = |key: &str| {
                let tag = instance.tags().iter().find(|t| t.key() == Some(key));
                tag.and_then(|t| t.value()).unwrap_or_default().to_string()
            };
            found.push(Found {
                id: instance.instance_id().unwrap_or_default().into(),
                run: tag("pipe:run"),
                job: tag("pipe:job"),
                attempt: tag("pipe:attempt"),
                kind: instance
                    .instance_type()
                    .map(|t| t.to_string())
                    .unwrap_or_default(),
                market: market(instance.instance_lifecycle().is_some()).into(),
                image: instance.image_id().unwrap_or_default().into(),
            });
        }
    }
    Ok(found)
}

async fn terminate(platform: &Platform, found: Vec<Found>) -> Result<()> {
    let mut ids: Vec<String> = found.into_iter().map(|f| f.id).collect();
    ids.sort();
    ids.dedup();
    // One at a time: AWS does none of them if it doesn't know one.
    for id in ids {
        let terminate = platform.ec2.terminate_instances().instance_ids(&id);
        match terminate.send().await {
            Ok(_) => println!("terminated {id}"),
            Err(e) if e.code() == Some("InvalidInstanceID.NotFound") => {}
            Err(e) => return Err(aws(e)),
        }
    }
    Ok(())
}

/// Terminates machines whose jobs are over, however that came about.
pub async fn reap(platform: &Platform) -> Result<()> {
    let mut over = Vec::new();
    for found in instances(platform, None).await? {
        let job = match Id::try_from(found.job.clone()) {
            Ok(id) => platform.job(&found.run, &id).await?,
            Err(_) => None,
        };
        if job.is_none_or(|j| j.status.ended().is_some()) {
            println!("{} has no job left", found.id);
            over.push(found);
        }
    }
    terminate(platform, over).await
}
