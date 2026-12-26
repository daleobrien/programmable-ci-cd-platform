//! The stack that acts.

use serde_json::{Map, Value, json};

use crate::deployer::{boundary, job_secrets};
use crate::{DAYS_LOGS_ARE_KEPT, Limits, NAME, arn, import};

const FUNCTION_SECONDS: u32 = 30;
/// Where GitHub sends its webhook.
const HOOK_ROUTE: &str = "POST /github";
/// It may have to ask for many machines before it's given one.
const LAUNCHER_SECONDS: u32 = 180;
/// The pages, and what is pressed on them. They check for themselves who is
/// asking.
const PAGES: [(&str, &str); 13] = [
    ("HomeRoute", "GET /"),
    ("RunPageRoute", "GET /view/{run}"),
    ("JobPageRoute", "GET /view/{run}/{job}"),
    ("SignInRoute", "GET /sign-in"),
    ("SignedInRoute", "GET /signed-in"),
    ("SignOutRoute", "POST /sign-out"),
    ("StartPageRoute", "GET /start"),
    ("OfferPageRoute", "GET /start/{repository}/{offer}"),
    ("PressRoute", "POST /"),
    ("PressRunRoute", "POST /view/{run}"),
    ("PressJobRoute", "POST /view/{run}/{job}"),
    ("ChooseRoute", "POST /start"),
    ("StartRoute", "POST /start/{repository}/{offer}"),
];
/// It copies the whole source of a commit.
const GITHUB_SECONDS: u32 = 300;

/// A machine that says nothing for this long is lost. It starts to talk
/// within a minute or two, and then does so every 30 seconds.
const SILENCE_SECONDS: u32 = 240;

/// Retries of a job, for each reason, and the first try.
const MOST_TRIES: u64 = 2 * limits::MOST_RETRIES + 1;

/// What comes from the machines stack. As parameters, because AWS won't
/// change an export while another stack uses it, and images do change.
pub const FROM_MACHINES: [&str; 5] = [
    "LaunchTemplate",
    "SecurityGroup",
    "Subnets",
    "ImageArm",
    "ImageX86",
];

/// Something below one of the storage stack's ARNs.
fn below(what: &str, path: &str) -> Value {
    json!({ "Fn::Join": ["", [import(what), path]] })
}

fn allow(actions: &[&str], resource: Value) -> Value {
    json!({ "Effect": "Allow", "Action": actions, "Resource": resource })
}

/// Something that EC2 has here.
fn ec2(resource: &str) -> Value {
    let arn = "arn:${AWS::Partition}:ec2:${AWS::Region}:${AWS::AccountId}:";
    json!({ "Fn::Sub": format!("{arn}{resource}") })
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
            "PermissionsBoundary": boundary(),
            "Policies": [{
                "PolicyName": "what-it-needs",
                "PolicyDocument": { "Version": "2012-10-17", "Statement": statements },
            }],
        },
    })
}

/// The functions, each with what it may do. The storage names here are the
/// ones that `control-plane` uses.
fn functions() -> [(&'static str, Vec<Value>); 9] {
    let table = || import("table-arn");
    let pipelines = || below("bucket-arn", "/pipelines/*");
    let send = || allow(&["sqs:SendMessage"], arn("Changes"));
    let look = || allow(&["dynamodb:Query", "dynamodb:GetItem"], table());
    let look_at = || allow(&["sqs:SendMessage"], arn("Looks"));
    let change = || {
        let actions = ["dynamodb:Query", "dynamodb:GetItem", "dynamodb:UpdateItem"];
        allow(&actions, table())
    };
    let load = || allow(&["s3:GetObject"], pipelines());
    let runs = || allow(&["dynamodb:Query"], below("table-arn", "/index/runs"));
    let any_machine = ec2("instance/*");
    // These two can't be narrowed any further.
    let find = || allow(&["ec2:DescribeInstances"], json!("*"));
    let answer = allow(
        &["states:SendTaskSuccess", "states:SendTaskHeartbeat"],
        json!("*"),
    );
    let terminate = || {
        let mut terminate = allow(&["ec2:TerminateInstances"], any_machine.clone());
        terminate["Condition"] =
            json!({ "StringEquals": { "aws:ResourceTag/pipe:platform": import("table") } });
        terminate
    };
    // Only marked as ours, and only from our launch template.
    let mut start = allow(&["ec2:RunInstances"], json!([any_machine, ec2("volume/*")]));
    start["Condition"] = json!({
        "StringEquals": { "aws:RequestTag/pipe:platform": import("table") },
        "ArnLike": { "ec2:LaunchTemplate": ec2("launch-template/${LaunchTemplate}") },
    });
    let mut tag = allow(&["ec2:CreateTags"], json!([any_machine, ec2("volume/*")]));
    tag["Condition"] = json!({ "StringEquals": { "ec2:CreateAction": "RunInstances" } });
    let image = |of: &str| {
        let arn = format!("arn:${{AWS::Partition}}:ec2:${{AWS::Region}}::image/${{{of}}}");
        json!({ "Fn::Sub": arn })
    };
    let with = allow(
        &["ec2:RunInstances"],
        json!([
            ec2("launch-template/${LaunchTemplate}"),
            ec2("security-group/${SecurityGroup}"),
            ec2("network-interface/*"),
            ec2("spot-instances-request/*"),
            ec2("subnet/*"),
            image("ImageArm"),
            image("ImageX86"),
        ]),
    );
    // Only items whose keys start like this. Never to change a run.
    let only = |action: &str, keys: &[&str]| {
        let mut only = allow(&[action], table());
        only["Condition"] = json!({ "ForAllValues:StringLike": { "dynamodb:LeadingKeys": keys } });
        only
    };
    [
        (
            "Api",
            vec![
                allow(&["dynamodb:Query", "dynamodb:PutItem"], table()),
                runs(),
                // To pause, and to put a run in its group.
                only("dynamodb:UpdateItem", &["PLATFORM", "GROUP#*"]),
                allow(
                    &["s3:PutObject", "s3:GetObject"],
                    json!([pipelines(), below("bucket-arn", "/sources/*")]),
                ),
                allow(&["s3:GetObject"], below("bucket-arn", "/outputs/*")),
                allow(&["logs:GetLogEvents"], arn("JobLogs")),
                send(),
            ],
        ),
        (
            "Scheduler",
            vec![
                allow(&["dynamodb:Query", "dynamodb:UpdateItem"], table()),
                allow(
                    &["s3:GetObject"],
                    // Whether a source is there, for a run to be run again.
                    json!([pipelines(), below("bucket-arn", "/sources/*")]),
                ),
                look_at(),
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
        ("Recorder", vec![change(), load(), send()]),
        (
            "Launcher",
            vec![
                change(),
                load(),
                find(),
                terminate(),
                start,
                with,
                tag,
                // For a job that is cancelled before it has a machine.
                allow(&["states:SendTaskSuccess"], json!("*")),
            ],
        ),
        (
            "Worker",
            vec![
                change(),
                load(),
                answer,
                allow(
                    &["s3:GetObject"],
                    json!([
                        below("bucket-arn", "/sources/*"),
                        below("bucket-arn", "/workers/*"),
                    ]),
                ),
                allow(
                    &["s3:GetObject", "s3:PutObject"],
                    json!([
                        below("bucket-arn", "/outputs/*"),
                        below("bucket-arn", "/caches/*"),
                        below("bucket-arn", "/checkpoints/*"),
                    ]),
                ),
                allow(
                    &["logs:CreateLogStream", "logs:PutLogEvents"],
                    arn("JobLogs"),
                ),
                // Those for jobs. Nothing else can read them, and this
                // can't read the platform's own.
                allow(&["secretsmanager:GetSecretValue"], job_secrets()),
            ],
        ),
        (
            "Waker",
            vec![
                allow(&["dynamodb:Query"], below("table-arn", "/index/active")),
                look(),
                find(),
                terminate(),
                send(),
            ],
        ),
        // Nothing calls this from outside, and only it can read the key.
        (
            "Github",
            vec![
                allow(&["secretsmanager:GetSecretValue"], import("github-key")),
                allow(&["dynamodb:Query", "dynamodb:PutItem"], table()),
                only("dynamodb:UpdateItem", &["GROUP#*"]),
                only("dynamodb:DeleteItem", &["REPO#*"]),
                allow(&["logs:GetLogEvents"], arn("JobLogs")),
                look_at(),
                allow(
                    &[
                        "sqs:ReceiveMessage",
                        "sqs:DeleteMessage",
                        "sqs:GetQueueAttributes",
                    ],
                    arn("Looks"),
                ),
                allow(
                    &["s3:GetObject", "s3:PutObject"],
                    json!([pipelines(), below("bucket-arn", "/sources/*")]),
                ),
                allow(&["s3:GetObject"], below("bucket-arn", "/outputs/*")),
                send(),
            ],
        ),
        // Anyone can call this, so it can do nothing but pass on what GitHub
        // has signed.
        (
            "Hook",
            vec![
                allow(&["secretsmanager:GetSecretValue"], import("github-hook")),
                look_at(),
            ],
        ),
        // Anyone can call this too, so it can only read. What someone presses
        // goes to the functions that they can't call, which look again at
        // whether it can be done.
        (
            "Web",
            vec![
                allow(&["secretsmanager:GetSecretValue"], import("web-sign-in")),
                only(
                    "dynamodb:Query",
                    &[
                        "RUN#*",
                        "GROUP#*",
                        "QUEUE",
                        "PLATFORM",
                        "REPO#*",
                        "REPOSITORIES",
                    ],
                ),
                runs(),
                load(),
                allow(&["logs:GetLogEvents"], arn("JobLogs")),
                send(),
                look_at(),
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
        "PIPE_JOB_LOGS": { "Ref": "JobLogs" },
        "PIPE_MAX_JOBS": limits.jobs.to_string(),
        "PIPE_MAX_JOBS_PER_RUN": limits.jobs_per_run.to_string(),
        "PIPE_MAX_CPUS": limits.cpus.to_string(),
        "PIPE_MAX_JOB_HOURS": limits.job_hours.to_string(),
    });
    // Only for the scheduler: the state machine needs the recorder first.
    if name == "Scheduler" {
        environment["PIPE_STATE_MACHINE"] = json!({ "Ref": "Job" });
    }
    if ["Launcher", "Worker"].contains(&name) {
        let given = json!({
            "PIPE_LAUNCH_TEMPLATE": { "Ref": "LaunchTemplate" },
            "PIPE_SUBNETS": { "Ref": "Subnets" },
            "PIPE_URL": { "Fn::GetAtt": ["Http", "ApiEndpoint"] },
            "PIPE_IMAGE_AARCH64": { "Ref": "ImageArm" },
            "PIPE_IMAGE_X86_64": { "Ref": "ImageX86" },
            "PIPE_WORKER_AARCH64": { "Ref": "WorkerArm" },
            "PIPE_WORKER_X86_64": { "Ref": "WorkerX86" },
        });
        let given = given.as_object().expect("just made").clone();
        environment
            .as_object_mut()
            .expect("just made")
            .extend(given);
    }
    if ["Scheduler", "Github", "Hook", "Web"].contains(&name) {
        environment["PIPE_LOOKS"] = json!({ "Ref": "Looks" });
    }
    if name == "Hook" {
        environment["PIPE_HOOK_SECRET"] = import("github-hook");
    }
    if name == "Web" {
        environment["PIPE_WEB_SECRET"] = import("web-sign-in");
        environment["PIPE_URL"] = json!({ "Fn::GetAtt": ["Http", "ApiEndpoint"] });
    }
    if name == "Github" {
        environment["PIPE_GITHUB_KEY"] = import("github-key");
        environment["PIPE_IMAGE_AARCH64"] = json!({ "Ref": "ImageArm" });
    }
    // More memory is also more of a CPU, and packing a source needs that.
    let (seconds, memory, disk) = match name {
        "Launcher" => (LAUNCHER_SECONDS, 256, 512),
        "Github" => (GITHUB_SECONDS, 1024, 4096),
        _ => (FUNCTION_SECONDS, 256, 512),
    };
    json!({
        "Type": "AWS::Lambda::Function",
        "Properties": {
            "Runtime": "provided.al2023",
            "Architectures": ["arm64"],
            "Handler": "bootstrap",
            "Code": { "S3Bucket": import("bucket"), "S3Key": { "Ref": "Program" } },
            "MemorySize": memory,
            "EphemeralStorage": { "Size": disk },
            "Timeout": seconds,
            "Role": arn(&format!("{name}Role")),
            "LoggingConfig": { "LogGroup": { "Ref": format!("{name}Log") } },
            "Environment": { "Variables": environment },
        },
    })
}

/// The life of one job. Every attempt at it goes through `Terminate`, however
/// it ends. The recorder says whether there is to be another.
fn job(limits: &Limits) -> Value {
    let retry = json!([{
        "ErrorEquals": ["States.ALL"],
        "IntervalSeconds": 2,
        "BackoffRate": 2,
        "MaxAttempts": 5,
    }]);
    let catch = |next: &str| json!([{ "ErrorEquals": ["States.ALL"], "ResultPath": "$.outcome", "Next": next }]);
    let hours = (limits.job_hours + 1) * MOST_TRIES;
    json!({
        "StartAt": "Run",
        // Each try has its own limit; this is in case that goes wrong. Step
        // Functions itself allows a year.
        "TimeoutSeconds": hours * 3600,
        "States": {
            // Starts a machine, then waits for it to say that it's done.
            "Run": {
                "Type": "Task",
                "Resource": "arn:aws:states:::lambda:invoke.waitForTaskToken",
                "Parameters": {
                    "FunctionName": "${Launcher}",
                    "Payload": {
                        "event": "launch",
                        "run.$": "$.run",
                        "job.$": "$.job",
                        "attempt.$": "$.tries.attempt",
                        "task_token.$": "$$.Task.Token",
                    },
                },
                "TimeoutSecondsPath": "$.timeout",
                "HeartbeatSeconds": SILENCE_SECONDS,
                "ResultPath": "$.outcome",
                "Retry": [
                    // The machine had its chance, so these end the attempt.
                    {
                        "ErrorEquals": ["States.Timeout", "States.HeartbeatTimeout"],
                        "MaxAttempts": 0,
                    },
                    // There was no machine to be had, or no way to ask.
                    {
                        "ErrorEquals": ["States.ALL"],
                        "IntervalSeconds": 15,
                        "BackoffRate": 2,
                        "MaxAttempts": 4,
                    },
                ],
                "Catch": catch("Terminate"),
                "Next": "Terminate",
            },
            "Terminate": {
                "Type": "Task",
                "Resource": "${Launcher}",
                "Parameters": { "event": "terminate", "run.$": "$.run", "job.$": "$.job" },
                "ResultPath": null,
                "Retry": retry,
                // The waker will get it. How the job went still stands.
                "Catch": [{
                    "ErrorEquals": ["States.ALL"],
                    "ResultPath": "$.not_terminated",
                    "Next": "Record",
                }],
                "Next": "Record",
            },
            "Record": {
                "Type": "Task",
                "Resource": "${Recorder}",
                "Parameters": {
                    "run.$": "$.run",
                    "job.$": "$.job",
                    "outcome.$": "$.outcome",
                    "tries.$": "$.tries",
                },
                "ResultPath": "$.next",
                "Retry": retry,
                "Next": "Again",
            },
            "Again": {
                "Type": "Choice",
                "Choices": [{
                    "Variable": "$.next.again",
                    "BooleanEquals": true,
                    "Next": "Wait",
                }],
                "Default": "Done",
            },
            "Wait": {
                "Type": "Wait",
                "SecondsPath": "$.next.wait",
                "Next": "Count",
            },
            "Count": {
                "Type": "Pass",
                "InputPath": "$.next.tries",
                "ResultPath": "$.tries",
                "Next": "Run",
            },
            "Done": { "Type": "Succeed" },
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

/// Has nothing in the control stack act, whoever or whatever asks. All that is
/// kept stays, so it can be turned on again.
pub fn turn_off(control: &mut Value) {
    let resources = control["Resources"].as_object_mut();
    for resource in resources.expect("a template has them").values_mut() {
        let (setting, value) = match resource["Type"].as_str() {
            // AWS then refuses every call to it.
            Some("AWS::Lambda::Function") => ("ReservedConcurrentExecutions", json!(0)),
            Some("AWS::Lambda::EventSourceMapping") => {
                // AWS takes no more here than the function may have. Left out,
                // it would stay as it was.
                resource["Properties"]["ScalingConfig"] = json!({});
                ("Enabled", json!(false))
            }
            Some("AWS::Events::Rule") => ("State", json!("DISABLED")),
            _ => continue,
        };
        resource["Properties"][setting] = value;
    }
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
    // Repositories to look at. What fails is dropped before long, as every one
    // is looked at again anyway.
    add(
        "Looks".into(),
        queue(json!({
            // A queue in order has to have a name that ends like this.
            "QueueName": format!("{NAME}-control-looks.fifo"),
            "FifoQueue": true,
            "VisibilityTimeout": GITHUB_SECONDS,
            "MessageRetentionPeriod": 3 * GITHUB_SECONDS,
        })),
    );
    add(
        "ChangesPolicy".into(),
        json!({
            "Type": "AWS::SQS::QueuePolicy",
            "Properties": {
                "Queues": [{ "Ref": "Changes" }, { "Ref": "FailedChanges" }, { "Ref": "Looks" }],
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

    add(
        "JobLogs".into(),
        json!({
            "Type": "AWS::Logs::LogGroup",
            "DeletionPolicy": "Delete",
            "UpdateReplacePolicy": "Delete",
            "Properties": { "RetentionInDays": DAYS_LOGS_ARE_KEPT },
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

    add(
        "GithubSource".into(),
        json!({
            "Type": "AWS::Lambda::EventSourceMapping",
            "Properties": {
                "EventSourceArn": arn("Looks"),
                "FunctionName": { "Ref": "Github" },
                "BatchSize": 1,
                // Repositories at once. AWS takes no less than 2.
                "ScalingConfig": { "MaximumConcurrency": 3 },
            },
        }),
    );

    let functions = json!([arn("Launcher"), arn("Recorder")]);
    let call = allow(&["lambda:InvokeFunction"], functions);
    add("JobRole".into(), role("states.amazonaws.com", vec![call]));
    add(
        "Job".into(),
        json!({
            "Type": "AWS::StepFunctions::StateMachine",
            "Properties": {
                "StateMachineType": "STANDARD",
                "RoleArn": arn("JobRole"),
                // As text, since a template can't have the null that is in it.
                "DefinitionString": job(limits).to_string(),
                "DefinitionSubstitutions": {
                    "Launcher": arn("Launcher"),
                    "Recorder": arn("Recorder"),
                },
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
    // A webhook can be lost, and GitHub doesn't send it again.
    add(
        "EveryFiveMinutes".into(),
        json!({
            "Type": "AWS::Events::Rule",
            "Properties": {
                "ScheduleExpression": "rate(5 minutes)",
                "Targets": [{
                    "Id": "github",
                    "Arn": arn("Github"),
                    "Input": json!({ "look": "everywhere" }).to_string(),
                }],
            },
        }),
    );
    let events = "events.amazonaws.com";
    let five = permission("Github", events, arn("EveryFiveMinutes"));
    add("EveryFiveMinutesPermission".into(), five);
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
    for function in ["Api", "Worker", "Hook", "Web"] {
        add(
            format!("HttpTo{function}"),
            json!({
                "Type": "AWS::ApiGatewayV2::Integration",
                "Properties": {
                    "ApiId": { "Ref": "Http" },
                    "IntegrationType": "AWS_PROXY",
                    "IntegrationUri": arn(function),
                    "PayloadFormatVersion": "2.0",
                },
            }),
        );
    }
    // GitHub signs what it sends in a way of its own, which the function checks.
    add(
        "HookRoute".into(),
        json!({
            "Type": "AWS::ApiGatewayV2::Route",
            "Properties": {
                "ApiId": { "Ref": "Http" },
                "RouteKey": HOOK_ROUTE,
                "AuthorizationType": "NONE",
                "Target": { "Fn::Sub": "integrations/${HttpToHook}" },
            },
        }),
    );
    // Machines have no AWS credentials to sign with. They show a token, which
    // the worker function checks.
    for (name, route) in [
        ("ProgramRoute", "GET /worker/program"),
        ("RegisterRoute", "POST /worker/register"),
        ("HeartbeatRoute", "POST /worker/heartbeat"),
        ("WriteRoute", "POST /worker/logs"),
        ("LinkRoute", "POST /worker/link"),
        ("FinishRoute", "POST /worker/finish"),
    ] {
        add(
            name.into(),
            json!({
                "Type": "AWS::ApiGatewayV2::Route",
                "Properties": {
                    "ApiId": { "Ref": "Http" },
                    "RouteKey": route,
                    "AuthorizationType": "NONE",
                    "Target": { "Fn::Sub": "integrations/${HttpToWorker}" },
                },
            }),
        );
    }
    for (name, route) in [
        ("SourceRoute", "POST /sources"),
        ("SubmitRoute", "POST /runs"),
        ("ListRoute", "GET /runs"),
        ("StatusRoute", "GET /runs/{run}"),
        ("CancelRoute", "POST /runs/{run}/cancel"),
        ("LogsRoute", "GET /runs/{run}/jobs/{job}/logs"),
        ("OutputRoute", "GET /runs/{run}/jobs/{job}/outputs/{output}"),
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
    for (name, route) in PAGES {
        add(
            name.into(),
            json!({
                "Type": "AWS::ApiGatewayV2::Route",
                "Properties": {
                    "ApiId": { "Ref": "Http" },
                    "RouteKey": route,
                    "AuthorizationType": "NONE",
                    "Target": { "Fn::Sub": "integrations/${HttpToWeb}" },
                },
            }),
        );
    }
    // Anyone can call these, and they mustn't take up functions that machines
    // wait for.
    let slowly = json!({ "ThrottlingRateLimit": 10, "ThrottlingBurstLimit": 20 });
    let open: Map<String, Value> = PAGES
        .iter()
        .map(|(_, route)| *route)
        .chain([HOOK_ROUTE])
        .map(|route| (route.into(), slowly.clone()))
        .collect();
    let mut named: Vec<&str> = PAGES.iter().map(|(name, _)| *name).collect();
    named.push("HookRoute");
    add(
        "HttpStage".into(),
        json!({
            "Type": "AWS::ApiGatewayV2::Stage",
            // It can't say anything of a route that isn't there yet.
            "DependsOn": named,
            "Properties": {
                "ApiId": { "Ref": "Http" },
                "StageName": "$default",
                "AutoDeploy": true,
                "DefaultRouteSettings": {
                    // Each machine asks about once a second at most.
                    "ThrottlingRateLimit": 50,
                    "ThrottlingBurstLimit": 100,
                },
                "RouteSettings": open,
            },
        }),
    );
    let calls = |path: &str| {
        let arn = "arn:${AWS::Partition}:execute-api:${AWS::Region}:${AWS::AccountId}:${Http}";
        json!({ "Fn::Sub": format!("{arn}/{path}") })
    };
    for function in ["Api", "Worker", "Hook", "Web"] {
        let from_http = permission(function, "apigateway.amazonaws.com", calls("*"));
        add(format!("HttpTo{function}Permission"), from_http);
    }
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
                    json!([
                        calls("$default/POST/sources"),
                        calls("$default/POST/runs"),
                        calls("$default/POST/runs/*/cancel"),
                        calls("$default/GET/runs"),
                        calls("$default/GET/runs/*"),
                    ]),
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

    let mut parameters = json!({
        "AlertEmail": { "Type": "String" },
        "Program": {
            "Type": "String",
            "Description": "Where the functions' program is in the bucket",
        },
        "WorkerArm": {
            "Type": "String",
            "Description": "Where the program for ARM machines is in the bucket",
        },
        "WorkerX86": {
            "Type": "String",
            "Description": "Where the program for x86 machines is in the bucket",
        },
    });
    for name in FROM_MACHINES {
        parameters[name] = json!({ "Type": "String" });
    }
    json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "pipe: takes runs and moves their jobs on",
        "Parameters": parameters,
        "Resources": all,
        "Outputs": {
            "Url": { "Value": { "Fn::GetAtt": ["Http", "ApiEndpoint"] } },
            "Submitter": { "Value": { "Ref": "Submitter" } },
            "Queue": { "Value": { "Ref": "Changes" } },
            "StateMachine": { "Value": { "Ref": "Job" } },
        },
    })
}
