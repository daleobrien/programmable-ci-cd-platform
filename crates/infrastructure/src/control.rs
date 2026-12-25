//! The stack that acts.

use serde_json::{Map, Value, json};

use crate::{DAYS_LOGS_ARE_KEPT, Limits, NAME, import};

const FUNCTION_SECONDS: u32 = 30;

fn arn(resource: &str) -> Value {
    json!({ "Fn::GetAtt": [resource, "Arn"] })
}

/// Something below one of the storage stack's ARNs.
fn below(what: &str, path: &str) -> Value {
    json!({ "Fn::Join": ["", [import(what), path]] })
}

fn allow(actions: &[&str], resource: Value) -> Value {
    json!({ "Effect": "Allow", "Action": actions, "Resource": resource })
}

fn role(service: &str, statements: Vec<Value>) -> Value {
    json!({
        "Type": "AWS::IAM::Role",
        "Properties": {
            "AssumeRolePolicyDocument": { "Version": "2012-10-17", "Statement": [{
                "Effect": "Allow",
                "Principal": { "Service": service },
                "Action": "sts:AssumeRole",
            }]},
            "Policies": [{
                "PolicyName": "what-it-needs",
                "PolicyDocument": { "Version": "2012-10-17", "Statement": statements },
            }],
        },
    })
}

/// The functions, each with what it may do. The storage names here are the
/// ones that `control-plane` uses.
fn functions() -> [(&'static str, Vec<Value>); 4] {
    let table = || import("table-arn");
    let pipelines = || below("bucket-arn", "/pipelines/*");
    let send = || allow(&["sqs:SendMessage"], arn("Changes"));
    let mut pause = allow(&["dynamodb:UpdateItem"], table());
    pause["Condition"] =
        json!({ "ForAllValues:StringEquals": { "dynamodb:LeadingKeys": ["PLATFORM"] } });
    [
        (
            "Api",
            vec![
                allow(&["dynamodb:Query", "dynamodb:PutItem"], table()),
                pause,
                allow(&["s3:PutObject"], pipelines()),
                send(),
            ],
        ),
        (
            "Scheduler",
            vec![
                allow(&["dynamodb:Query", "dynamodb:UpdateItem"], table()),
                allow(&["s3:GetObject"], pipelines()),
                allow(&["states:StartExecution"], json!({ "Ref": "Job" })),
                allow(
                    &[
                        "sqs:ReceiveMessage",
                        "sqs:DeleteMessage",
                        "sqs:GetQueueAttributes",
                    ],
                    arn("Changes"),
                ),
            ],
        ),
        (
            "Recorder",
            vec![
                allow(&["dynamodb:Query", "dynamodb:UpdateItem"], table()),
                send(),
            ],
        ),
        (
            "Waker",
            vec![
                allow(&["dynamodb:Query"], below("table-arn", "/index/active")),
                send(),
            ],
        ),
    ]
}

fn function(name: &str, limits: &Limits) -> Value {
    let mut environment = json!({
        "PIPE_FUNCTION": name.to_lowercase(),
        "PIPE_TABLE": import("table"),
        "PIPE_BUCKET": import("bucket"),
        "PIPE_QUEUE": { "Ref": "Changes" },
        "PIPE_MAX_JOBS": limits.jobs.to_string(),
        "PIPE_MAX_JOBS_PER_RUN": limits.jobs_per_run.to_string(),
        "PIPE_MAX_CPUS": limits.cpus.to_string(),
        "PIPE_MAX_JOB_HOURS": limits.job_hours.to_string(),
    });
    // Only for the scheduler: the state machine needs the recorder first.
    if name == "Scheduler" {
        environment["PIPE_STATE_MACHINE"] = json!({ "Ref": "Job" });
    }
    json!({
        "Type": "AWS::Lambda::Function",
        "Properties": {
            "Runtime": "provided.al2023",
            "Architectures": ["arm64"],
            "Handler": "bootstrap",
            "Code": { "S3Bucket": import("bucket"), "S3Key": { "Ref": "Program" } },
            "MemorySize": 256,
            "Timeout": FUNCTION_SECONDS,
            "Role": arn(&format!("{name}Role")),
            "LoggingConfig": { "LogGroup": { "Ref": format!("{name}Log") } },
            "Environment": { "Variables": environment },
        },
    })
}

/// The life of one job. There are no workers until Phase 5, so for now every
/// job fails, and says why.
fn job(limits: &Limits) -> Value {
    let retry = json!([{
        "ErrorEquals": ["States.ALL"],
        "IntervalSeconds": 2,
        "BackoffRate": 2,
        "MaxAttempts": 5,
    }]);
    json!({
        "StartAt": "RecordStart",
        "TimeoutSeconds": (limits.job_hours + 1) * 3600,
        "States": {
            "RecordStart": {
                "Type": "Task",
                "Resource": "${Recorder}",
                "Parameters": { "event": "started", "run.$": "$.run", "job.$": "$.job" },
                "ResultPath": null,
                "Retry": retry,
                "Catch": [{
                    "ErrorEquals": ["States.ALL"],
                    "ResultPath": "$.outcome",
                    "Next": "RecordResult",
                }],
                "Next": "Execute",
            },
            "Execute": {
                "Type": "Pass",
                "Result": {
                    "status": "failed",
                    "reason": "this platform can't run commands yet",
                },
                "ResultPath": "$.outcome",
                "Next": "RecordResult",
            },
            "RecordResult": {
                "Type": "Task",
                "Resource": "${Recorder}",
                "Parameters": {
                    "event": "finished",
                    "run.$": "$.run",
                    "job.$": "$.job",
                    "outcome.$": "$.outcome",
                },
                "Retry": retry,
                "End": true,
            },
        },
    })
}

fn alarm(about: &str, namespace: &str, metric: &str, dimensions: Value) -> Value {
    json!({
        "Type": "AWS::CloudWatch::Alarm",
        "Properties": {
            "AlarmDescription": format!("{NAME}: {about}"),
            "Namespace": namespace,
            "MetricName": metric,
            "Dimensions": dimensions,
            "Statistic": if namespace == "AWS/SQS" { "Maximum" } else { "Sum" },
            "Period": 300,
            "EvaluationPeriods": 1,
            "Threshold": 0,
            "ComparisonOperator": "GreaterThanThreshold",
            "TreatMissingData": "notBreaching",
            "AlarmActions": [{ "Ref": "Alerts" }],
        },
    })
}

/// Lets a service call a function, for one of its resources only.
fn permission(function: &str, service: &str, source: Value) -> Value {
    json!({
        "Type": "AWS::Lambda::Permission",
        "Properties": {
            "FunctionName": { "Ref": function },
            "Action": "lambda:InvokeFunction",
            "Principal": service,
            "SourceArn": source,
        },
    })
}

pub fn control(limits: &Limits) -> Value {
    let mut all = Map::new();
    let mut add = |name: String, resource: Value| {
        let before = all.insert(name, resource);
        assert!(before.is_none(), "two resources with one name");
    };

    // Messages that a run has changed, and those that kept failing.
    let queue = |more: Value| {
        let mut queue = json!({
            "Type": "AWS::SQS::Queue",
            "Properties": { "SqsManagedSseEnabled": true, "MessageRetentionPeriod": 1_209_600 },
        });
        let properties = queue["Properties"].as_object_mut().expect("just made");
        properties.extend(more.as_object().cloned().unwrap_or_default());
        queue
    };
    add("FailedChanges".into(), queue(json!({})));
    add(
        "Changes".into(),
        queue(json!({
            // Six times the function's, as AWS advises.
            "VisibilityTimeout": FUNCTION_SECONDS * 6,
            "RedrivePolicy": {
                "deadLetterTargetArn": arn("FailedChanges"),
                "maxReceiveCount": 5,
            },
        })),
    );
    add(
        "ChangesPolicy".into(),
        json!({
            "Type": "AWS::SQS::QueuePolicy",
            "Properties": {
                "Queues": [{ "Ref": "Changes" }, { "Ref": "FailedChanges" }],
                "PolicyDocument": { "Version": "2012-10-17", "Statement": [{
                    "Sid": "OnlyEncryptedConnections",
                    "Effect": "Deny",
                    "Principal": "*",
                    "Action": "sqs:*",
                    "Resource": "*",
                    "Condition": { "Bool": { "aws:SecureTransport": "false" } },
                }]},
            },
        }),
    );

    add(
        "Alerts".into(),
        json!({
            "Type": "AWS::SNS::Topic",
            "Properties": {
                "Subscription": [{ "Protocol": "email", "Endpoint": { "Ref": "AlertEmail" } }],
            },
        }),
    );

    for (name, mut statements) in functions() {
        let log = format!("{name}Log");
        add(
            log.clone(),
            json!({
                "Type": "AWS::Logs::LogGroup",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Delete",
                "Properties": { "RetentionInDays": DAYS_LOGS_ARE_KEPT },
            }),
        );
        statements.push(allow(
            &["logs:CreateLogStream", "logs:PutLogEvents"],
            arn(&log),
        ));
        add(
            format!("{name}Role"),
            role("lambda.amazonaws.com", statements),
        );
        add(name.into(), function(name, limits));
        let dimensions = json!([{ "Name": "FunctionName", "Value": { "Ref": name } }]);
        let about = format!("the {} is failing", name.to_lowercase());
        let alarm = alarm(&about, "AWS/Lambda", "Errors", dimensions);
        add(format!("{name}Alarm"), alarm);
    }

    add(
        "SchedulerSource".into(),
        json!({
            "Type": "AWS::Lambda::EventSourceMapping",
            "Properties": {
                "EventSourceArn": arn("Changes"),
                "FunctionName": { "Ref": "Scheduler" },
                // One, so that a bad message doesn't hold up others.
                "BatchSize": 1,
                "ScalingConfig": { "MaximumConcurrency": 5 },
            },
        }),
    );

    let call_recorder = allow(&["lambda:InvokeFunction"], arn("Recorder"));
    add(
        "JobRole".into(),
        role("states.amazonaws.com", vec![call_recorder]),
    );
    add(
        "Job".into(),
        json!({
            "Type": "AWS::StepFunctions::StateMachine",
            "Properties": {
                "StateMachineType": "STANDARD",
                "RoleArn": arn("JobRole"),
                // As text, since a template can't have the null that is in it.
                "DefinitionString": job(limits).to_string(),
                "DefinitionSubstitutions": { "Recorder": arn("Recorder") },
            },
        }),
    );

    // A state machine that stops without saying how its job ended.
    add(
        "LostJobs".into(),
        json!({
            "Type": "AWS::Events::Rule",
            "Properties": {
                "EventPattern": {
                    "source": ["aws.states"],
                    "detail-type": ["Step Functions Execution Status Change"],
                    "detail": {
                        "stateMachineArn": [{ "Ref": "Job" }],
                        "status": ["FAILED", "TIMED_OUT", "ABORTED"],
                    },
                },
                "Targets": [{ "Id": "recorder", "Arn": arn("Recorder") }],
            },
        }),
    );
    add(
        "EveryMinute".into(),
        json!({
            "Type": "AWS::Events::Rule",
            "Properties": {
                "ScheduleExpression": "rate(1 minute)",
                "Targets": [{ "Id": "waker", "Arn": arn("Waker") }],
            },
        }),
    );
    let events = "events.amazonaws.com";
    let lost = permission("Recorder", events, arn("LostJobs"));
    add("LostJobsPermission".into(), lost);
    let minute = permission("Waker", events, arn("EveryMinute"));
    add("EveryMinutePermission".into(), minute);

    add(
        "Http".into(),
        json!({
            "Type": "AWS::ApiGatewayV2::Api",
            "Properties": { "Name": NAME, "ProtocolType": "HTTP" },
        }),
    );
    add(
        "HttpToApi".into(),
        json!({
            "Type": "AWS::ApiGatewayV2::Integration",
            "Properties": {
                "ApiId": { "Ref": "Http" },
                "IntegrationType": "AWS_PROXY",
                "IntegrationUri": arn("Api"),
                "PayloadFormatVersion": "2.0",
            },
        }),
    );
    for (name, route) in [
        ("SubmitRoute", "POST /runs"),
        ("StatusRoute", "GET /runs/{run}"),
        ("PauseRoute", "POST /pause"),
        ("ResumeRoute", "POST /resume"),
    ] {
        add(
            name.into(),
            json!({
                "Type": "AWS::ApiGatewayV2::Route",
                "Properties": {
                    "ApiId": { "Ref": "Http" },
                    "RouteKey": route,
                    "AuthorizationType": "AWS_IAM",
                    "Target": { "Fn::Sub": "integrations/${HttpToApi}" },
                },
            }),
        );
    }
    add(
        "HttpStage".into(),
        json!({
            "Type": "AWS::ApiGatewayV2::Stage",
            "Properties": {
                "ApiId": { "Ref": "Http" },
                "StageName": "$default",
                "AutoDeploy": true,
                "DefaultRouteSettings": {
                    "ThrottlingRateLimit": 10,
                    "ThrottlingBurstLimit": 20,
                },
            },
        }),
    );
    let calls = |path: &str| {
        let arn = "arn:${AWS::Partition}:execute-api:${AWS::Region}:${AWS::AccountId}:${Http}";
        json!({ "Fn::Sub": format!("{arn}/{path}") })
    };
    let from_http = permission("Api", "apigateway.amazonaws.com", calls("*"));
    add("HttpPermission".into(), from_http);
    // For people and programs who start runs. Pausing is for whoever runs
    // the platform.
    add(
        "Submitter".into(),
        json!({
            "Type": "AWS::IAM::ManagedPolicy",
            "Properties": {
                "Description": "Start pipe runs and see how they are going",
                "PolicyDocument": { "Version": "2012-10-17", "Statement": [allow(
                    &["execute-api:Invoke"],
                    json!([calls("$default/POST/runs"), calls("$default/GET/runs/*")]),
                )]},
            },
        }),
    );

    let of = |name: &str, value: Value| json!([{ "Name": name, "Value": value }]);
    let failed = of(
        "QueueName",
        json!({ "Fn::GetAtt": ["FailedChanges", "QueueName"] }),
    );
    let about = "a run keeps failing to move on";
    let metric = "ApproximateNumberOfMessagesVisible";
    add(
        "FailedChangesAlarm".into(),
        alarm(about, "AWS/SQS", metric, failed),
    );
    for (name, metric) in [
        ("JobFailed", "ExecutionsFailed"),
        ("JobTimedOut", "ExecutionsTimedOut"),
    ] {
        let machine = of("StateMachineArn", json!({ "Ref": "Job" }));
        let about = "a job's state machine broke";
        add(
            format!("{name}Alarm"),
            alarm(about, "AWS/States", metric, machine),
        );
    }

    json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "pipe: takes runs and moves their jobs on",
        "Parameters": {
            "AlertEmail": { "Type": "String" },
            "Program": {
                "Type": "String",
                "Description": "Where the functions' program is in the bucket",
            },
        },
        "Resources": all,
        "Outputs": {
            "Url": { "Value": { "Fn::GetAtt": ["Http", "ApiEndpoint"] } },
            "Submitter": { "Value": { "Ref": "Submitter" } },
            "Queue": { "Value": { "Ref": "Changes" } },
            "StateMachine": { "Value": { "Ref": "Job" } },
        },
    })
}
