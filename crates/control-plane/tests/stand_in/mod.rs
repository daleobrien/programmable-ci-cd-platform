//! A platform in a stand-in for AWS, for tests here and of the worker.

use std::sync::atomic::{AtomicU32, Ordering};

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_dynamodb::config::Credentials;
use aws_sdk_dynamodb::types::{
    AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection,
    ProjectionType, ScalarAttributeType,
};
use control_plane::{Image, Limits, Machines, Platform, Settings};
use pipeline_api::*;
use serde_json::Value;

pub struct Aws {
    pub platform: Platform,
    pub config: SdkConfig,
    pub settings: Settings,
}

pub const LIMITS: Limits = Limits {
    jobs: 4,
    jobs_per_run: 3,
    cpus: 16,
    job_hours: 30,
};

pub async fn aws(limits: Limits) -> Aws {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "pipe-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let address = std::env::var("PIPE_TEST_AWS").expect("PIPE_TEST_AWS is the stand-in's address");
    assert!(address.starts_with("http://127.0.0.1:"), "not a stand-in");
    let config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new("test", "test", None, None, "test"))
        .endpoint_url(address)
        .load()
        .await;

    let attribute = |name: &str| {
        let kind = ScalarAttributeType::S;
        let named = AttributeDefinition::builder().attribute_name(name);
        named.attribute_type(kind).build().unwrap()
    };
    let key = |name: &str, kind| {
        let named = KeySchemaElement::builder().attribute_name(name);
        named.key_type(kind).build().unwrap()
    };
    let only_keys = Projection::builder().projection_type(ProjectionType::KeysOnly);
    let index = GlobalSecondaryIndex::builder()
        .index_name("active")
        .key_schema(key("active", KeyType::Hash))
        .key_schema(key("created", KeyType::Range))
        .projection(only_keys.build())
        .build();
    let named = [
        "status", "pipeline", "commit", "branch", "project", "ended", "origin",
    ];
    let some = Projection::builder().projection_type(ProjectionType::Include);
    let some = named
        .iter()
        .fold(some, |some, name| some.non_key_attributes(*name));
    let runs = GlobalSecondaryIndex::builder()
        .index_name("runs")
        .key_schema(key("listed", KeyType::Hash))
        .key_schema(key("created", KeyType::Range))
        .projection(some.build())
        .build();
    let table = aws_sdk_dynamodb::Client::new(&config)
        .create_table()
        .table_name(&name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key("pk", KeyType::Hash))
        .key_schema(key("sk", KeyType::Range))
        .global_secondary_indexes(index.unwrap())
        .global_secondary_indexes(runs.unwrap());
    let table = ["pk", "sk", "active", "created", "listed"]
        .iter()
        .fold(table, |table, name| {
            table.attribute_definitions(attribute(name))
        });
    table.send().await.unwrap();

    let s3 = aws_sdk_s3::config::Builder::from(&config).force_path_style(true);
    let s3 = aws_sdk_s3::Client::from_conf(s3.build());
    s3.create_bucket().bucket(&name).send().await.unwrap();
    let sqs = aws_sdk_sqs::Client::new(&config);
    let queue = sqs.create_queue().queue_name(&name).send().await.unwrap();
    let looks = sqs.create_queue().queue_name(format!("{name}.fifo"));
    let looks = looks.attributes(aws_sdk_sqs::types::QueueAttributeName::FifoQueue, "true");
    let looks = looks.send().await.unwrap();
    let machine = aws_sdk_sfn::Client::new(&config)
        .create_state_machine()
        .name(&name)
        .role_arn("arn:aws:iam::123456789012:role/test")
        .definition(r#"{"StartAt":"End","States":{"End":{"Type":"Succeed"}}}"#)
        .send()
        .await
        .unwrap();

    // A new network and image for each test, so that none sees another's
    // machines.
    let ec2 = aws_sdk_ec2::Client::new(&config);
    let vpc = ec2.create_vpc().cidr_block("10.0.0.0/16").send().await;
    let vpc = vpc.unwrap().vpc.unwrap().vpc_id.unwrap();
    let subnet = ec2.create_subnet().vpc_id(vpc).cidr_block("10.0.0.0/20");
    let subnet = subnet.send().await.unwrap().subnet.unwrap();
    let data = aws_sdk_ec2::types::RequestLaunchTemplateData::builder();
    let data = data.ebs_optimized(true).build();
    let template = ec2.create_launch_template().launch_template_name(&name);
    let template = template.launch_template_data(data).send().await.unwrap();
    let ami = ec2.register_image().name(&name).send().await.unwrap();
    let image = Image {
        ami: ami.image_id.unwrap(),
        worker: format!("workers/arm-{}", "a".repeat(64)),
    };
    let logs = aws_sdk_cloudwatchlogs::Client::new(&config);
    let group = logs.create_log_group().log_group_name(&name);
    group.send().await.unwrap();

    let settings = Settings {
        job_logs: name.clone(),
        github: None,
        hook_secret: String::new(),
        web: None,
        machines: Some(Machines {
            launch_template: template
                .launch_template
                .unwrap()
                .launch_template_id
                .unwrap(),
            subnets: vec![subnet.subnet_id.unwrap()],
            url: "https://api.test".into(),
            x86_64: image.clone(),
            aarch64: image,
        }),
        table: name.clone(),
        bucket: name,
        queue: queue.queue_url.unwrap(),
        looks: looks.queue_url.unwrap(),
        state_machine: machine.state_machine_arn,
        limits,
    };
    Aws {
        platform: Platform::new(&config, settings.clone()),
        config,
        settings,
    }
}

pub fn pipeline(define: impl FnOnce(&Pipeline)) -> Value {
    let mut evaluation = Pipelines::new().add("test", define).evaluate();
    let evaluated = evaluation.pipelines.remove(0);
    assert_eq!(evaluated.mistakes, []);
    serde_json::from_str(&evaluated.document.unwrap().to_string()).unwrap()
}
