//! What has to be true of the templates, whatever is in them.

use std::collections::BTreeSet;

use infrastructure::{
    FROM_MACHINES, Limits, budget, control, deployer, machines, storage, turn_off,
};
use serde_json::{Value, json};

const LIMITS: Limits = Limits {
    jobs: 8,
    jobs_per_run: 4,
    cpus: 128,
    job_hours: 30,
};

const SUBJECT: &str = "repo:someone@1/pipe@2";

fn the_deployer() -> Value {
    deployer(SUBJECT, r#"{"max_jobs":8}"#, true)
}

/// Calls `f` for every value with this key, however deep.
fn each<'a>(value: &'a Value, key: &str, f: &mut impl FnMut(&'a Value)) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if k == key {
                    f(v);
                }
                each(v, key, f);
            }
        }
        Value::Array(all) => all.iter().for_each(|v| each(v, key, f)),
        _ => {}
    }
}

fn of_type<'a>(template: &'a Value, kind: &str) -> Vec<(&'a String, &'a Value)> {
    let resources = template["Resources"].as_object().unwrap().iter();
    let found: Vec<_> = resources.filter(|(_, r)| r["Type"] == kind).collect();
    assert!(!found.is_empty(), "no {kind}");
    found
}

/// The state machine for a job.
fn definition(template: &Value) -> Value {
    let text = &template["Resources"]["Job"]["Properties"]["DefinitionString"];
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

#[test]
fn cloudformation_takes_no_nulls() {
    fn has_null(value: &Value) -> bool {
        match value {
            Value::Null => true,
            Value::Array(all) => all.iter().any(has_null),
            Value::Object(map) => map.values().any(has_null),
            _ => false,
        }
    }
    for template in [
        the_deployer(),
        budget(),
        storage(),
        machines(),
        control(&LIMITS),
    ] {
        assert!(!has_null(&template));
    }
}

#[test]
fn stacks_import_only_what_others_export() {
    let mut exported = BTreeSet::new();
    for template in [the_deployer(), storage()] {
        each(&template["Outputs"], "Export", &mut |e| {
            exported.insert(e["Name"].as_str().unwrap().to_string());
        });
    }
    let mut imported = BTreeSet::new();
    for template in [machines(), control(&LIMITS)] {
        each(&template, "Fn::ImportValue", &mut |name| {
            imported.insert(name.as_str().unwrap().to_string());
        });
    }
    assert_eq!(imported, exported);
}

#[test]
fn control_is_given_what_machines_makes() {
    let machines = machines();
    let made = machines["Outputs"].as_object().unwrap();
    let made: BTreeSet<&str> = made.keys().map(String::as_str).collect();
    assert_eq!(made, BTreeSet::from(FROM_MACHINES));
}

#[test]
fn no_role_can_do_or_reach_everything() {
    // AWS has no way to narrow these.
    const ANYWHERE: [&str; 3] = [
        "ec2:DescribeInstances",
        "states:SendTaskSuccess",
        "states:SendTaskHeartbeat",
    ];
    let template = control(&LIMITS);
    let mut statements = 0;
    for (name, role) in of_type(&template, "AWS::IAM::Role") {
        let role = &role["Properties"];
        assert_eq!(role["ManagedPolicyArns"], Value::Null, "{name}");
        each(&role["Policies"], "Statement", &mut |all| {
            for statement in all.as_array().unwrap() {
                statements += 1;
                for action in statement["Action"].as_array().unwrap() {
                    let action = action.as_str().unwrap();
                    assert!(!action.contains('*'), "{name}: {action}");
                    let anywhere = statement["Resource"] == "*";
                    assert_eq!(anywhere, ANYWHERE.contains(&action), "{name}: {action}");
                    // Never a machine that isn't ours.
                    if action == "ec2:TerminateInstances" {
                        let tag = "aws:ResourceTag/pipe:platform";
                        assert!(statement["Condition"]["StringEquals"][tag].is_object());
                    }
                }
            }
        });
    }
    assert!(statements > 10);
}

#[test]
fn the_api_cannot_change_a_run() {
    let control = control(&LIMITS);
    let role = &control["Resources"]["ApiRole"]["Properties"]["Policies"][0];
    let mut found = 0;
    for statement in statements(role) {
        if actions(statement).any(|a| a == "dynamodb:UpdateItem") {
            let keys = &statement["Condition"]["ForAllValues:StringLike"]["dynamodb:LeadingKeys"];
            assert_eq!(*keys, json!(["PLATFORM", "GROUP#*"]));
            found += 1;
        }
    }
    assert_eq!(found, 1);
}

#[test]
fn what_reads_github_cannot_change_a_run() {
    let control = control(&LIMITS);
    let role = &control["Resources"]["GithubRole"]["Properties"]["Policies"][0];
    let keys = |action: &str| {
        let mut found = statements(role)
            .iter()
            .filter(|s| actions(s).any(|a| a == action));
        let one = found.next().unwrap();
        assert!(found.next().is_none(), "{action}");
        one["Condition"]["ForAllValues:StringLike"]["dynamodb:LeadingKeys"].clone()
    };
    assert_eq!(keys("dynamodb:UpdateItem"), json!(["GROUP#*"]));
    assert_eq!(keys("dynamodb:DeleteItem"), json!(["REPO#*"]));
}

#[test]
fn what_anyone_can_call_can_only_pass_a_message_on() {
    let control = control(&LIMITS);
    let role = &control["Resources"]["HookRole"]["Properties"]["Policies"][0];
    let may: BTreeSet<&str> = statements(role).iter().flat_map(actions).collect();
    let expect = [
        "logs:CreateLogStream",
        "logs:PutLogEvents",
        "secretsmanager:GetSecretValue",
        "sqs:SendMessage",
    ];
    assert_eq!(may, expect.into());
    // And never read the key.
    let role = role.to_string();
    assert!(role.contains("github-hook") && !role.contains("github-key"));
    let stage = &control["Resources"]["HttpStage"];
    // What anyone can call is slowed, once there is such a route.
    let settings = stage["Properties"]["RouteSettings"].as_object().unwrap();
    let after = stage["DependsOn"].as_array().unwrap();
    let mut open = 0;
    for (name, route) in of_type(&control, "AWS::ApiGatewayV2::Route") {
        let route = &route["Properties"];
        let to = route["Target"]["Fn::Sub"].as_str().unwrap();
        if to.contains("HttpToHook") || to.contains("HttpToWeb") {
            open += 1;
            let limit = &settings[route["RouteKey"].as_str().unwrap()];
            assert_eq!(limit["ThrottlingRateLimit"], 10, "{name}");
            assert!(after.iter().any(|a| a == name), "{name}");
        }
    }
    assert_eq!((settings.len(), after.len()), (open, open));
}

#[test]
fn the_pages_can_only_read_and_ask() {
    let control = control(&LIMITS);
    let role = &control["Resources"]["WebRole"]["Properties"]["Policies"][0];
    let may: BTreeSet<&str> = statements(role).iter().flat_map(actions).collect();
    let expect = [
        "dynamodb:Query",
        "logs:CreateLogStream",
        "logs:GetLogEvents",
        "logs:PutLogEvents",
        "s3:GetObject",
        "secretsmanager:GetSecretValue",
        "sqs:SendMessage",
    ];
    assert_eq!(may, expect.into());
    let text = role.to_string();
    assert!(text.contains("web-sign-in") && !text.contains("github-"));
    // Nor can it start a machine, or read anyone's source.
    assert!(!text.contains("ec2") && !text.contains("sources"));
    for statement in statements(role) {
        // Its own log is the only one it writes to.
        if actions(statement).any(|a| a == "logs:PutLogEvents") {
            assert_eq!(statement["Resource"]["Fn::GetAtt"][0], "WebLog");
        }
        let whole = statement["Resource"]["Fn::ImportValue"] == "pipe-table-arn";
        if whole {
            let keys = &statement["Condition"]["ForAllValues:StringLike"];
            let keys = keys["dynamodb:LeadingKeys"].to_string();
            assert!(keys.contains("RUN#*") && !keys.contains("\"*\""), "{keys}");
        }
    }
}

#[test]
fn nothing_can_reach_a_machine_or_borrow_its_credentials() {
    let template = machines();
    for (name, group) in of_type(&template, "AWS::EC2::SecurityGroup") {
        let into = &group["Properties"]["SecurityGroupIngress"];
        assert_eq!(into.as_array().unwrap().len(), 0, "{name}");
    }
    for (_, launch) in of_type(&template, "AWS::EC2::LaunchTemplate") {
        let data = &launch["Properties"]["LaunchTemplateData"];
        assert_eq!(data["IamInstanceProfile"], Value::Null);
        assert_eq!(data["InstanceInitiatedShutdownBehavior"], "terminate");
        assert_eq!(data["MetadataOptions"]["HttpTokens"], "required");
    }
}

#[test]
fn only_machines_github_and_pages_are_unsigned() {
    for (name, route) in of_type(&control(&LIMITS), "AWS::ApiGatewayV2::Route") {
        let route = &route["Properties"];
        let key = route["RouteKey"].as_str().unwrap();
        let (kind, function) = match key {
            "POST /github" => ("NONE", "HttpToHook"),
            key if key.contains(" /worker/") => ("NONE", "HttpToWorker"),
            "GET /" | "POST /" | "GET /sign-in" | "GET /signed-in" | "POST /sign-out" => {
                ("NONE", "HttpToWeb")
            }
            key if key.contains(" /view/") || key.contains(" /start") => ("NONE", "HttpToWeb"),
            _ => ("AWS_IAM", "HttpToApi"),
        };
        assert_eq!(route["AuthorizationType"], kind, "{name}");
        let target = route["Target"]["Fn::Sub"].as_str().unwrap();
        assert!(target.contains(function), "{name}");
    }
}

#[test]
fn nothing_is_kept_or_runs_for_ever() {
    let template = control(&LIMITS);
    let machines = machines();
    for template in [&template, &machines] {
        for (name, log) in of_type(template, "AWS::Logs::LogGroup") {
            assert!(log["Properties"]["RetentionInDays"].is_u64(), "{name}");
        }
    }
    // Without a log group of ours, AWS makes one that never expires.
    for (template, kind, setting, group) in [
        (
            &template,
            "AWS::Lambda::Function",
            "LoggingConfig",
            "LogGroup",
        ),
        (
            &machines,
            "AWS::ImageBuilder::Image",
            "LoggingConfiguration",
            "LogGroupName",
        ),
    ] {
        for (name, resource) in of_type(template, kind) {
            let log = &resource["Properties"][setting][group]["Ref"];
            let log = log.as_str().unwrap_or_else(|| panic!("{name} has no log"));
            assert_eq!(template["Resources"][log]["Type"], "AWS::Logs::LogGroup");
        }
    }
    // Longer than every try at a job, so that the job's own limit comes first.
    let limit = definition(&template)["TimeoutSeconds"].as_u64().unwrap();
    assert_eq!(limit, 11 * 31 * 3600);
    for (_, bucket) in of_type(&storage(), "AWS::S3::Bucket") {
        let rules = bucket["Properties"]["LifecycleConfiguration"]["Rules"].as_array();
        let expires = |prefix: &str| {
            let mut rules = rules.unwrap().iter().filter(|r| r["Prefix"] == prefix);
            rules.any(|r| r["Status"] == "Enabled" && r["ExpirationInDays"].is_u64())
        };
        for prefix in [
            "pipelines/",
            "sources/",
            "caches/",
            "checkpoints/",
            "templates/",
        ] {
            assert!(expires(prefix), "{prefix}");
        }
    }
    of_type(&budget(), "AWS::Budgets::Budget");
}

#[test]
fn everything_that_can_fail_has_an_alarm() {
    let template = control(&LIMITS);
    let mut watched = BTreeSet::new();
    for (_, alarm) in of_type(&template, "AWS::CloudWatch::Alarm") {
        assert_eq!(alarm["Properties"]["AlarmActions"][0]["Ref"], "Alerts");
        each(&alarm["Properties"]["Dimensions"], "Ref", &mut |r| {
            watched.insert(r.as_str().unwrap().to_string());
        });
    }
    for (name, _) in of_type(&template, "AWS::Lambda::Function") {
        assert!(watched.contains(name), "{name}");
    }
}

#[test]
fn every_step_of_a_job_leads_to_another() {
    let job = definition(&control(&LIMITS));
    let steps = job["States"].as_object().unwrap();
    let mut named = BTreeSet::from([job["StartAt"].as_str().unwrap()]);
    for key in ["Next", "Default"] {
        each(&job["States"], key, &mut |next| {
            named.insert(next.as_str().unwrap());
        });
    }
    // None is missing, and none is never reached.
    assert_eq!(named, steps.keys().map(String::as_str).collect());
    // However a try goes, its machine is terminated and how it ended is
    // written down.
    for (from, to) in [("Run", "Terminate"), ("Terminate", "Record")] {
        assert_eq!(steps[from]["Next"], to);
        assert_eq!(steps[from]["Catch"][0]["Next"], to);
        assert_eq!(steps[from]["Catch"][0]["ErrorEquals"][0], "States.ALL");
    }
    for (name, step) in steps.iter().filter(|(_, s)| s["Type"] == "Task") {
        assert!(step["Retry"].is_array(), "{name}");
    }
}

fn statements(policy: &Value) -> &Vec<Value> {
    policy["PolicyDocument"]["Statement"].as_array().unwrap()
}

fn actions(statement: &Value) -> impl Iterator<Item = &str> {
    let actions = statement["Action"].as_array().unwrap().iter();
    actions.map(|a| a.as_str().unwrap())
}

/// Whether a pattern of AWS's, where `*` is anything, takes this.
fn matches(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((start, rest)) => text.strip_prefix(start).is_some_and(|text| {
            (0..=text.len()).any(|n| text.is_char_boundary(n) && matches(rest, &text[n..]))
        }),
    }
}

#[test]
fn every_role_the_pipeline_deploys_is_bounded() {
    let template = the_deployer();
    let boundary = statements(&template["Resources"]["Boundary"]["Properties"]);
    let within = |action: &str| {
        let mut allowed = boundary.iter().flat_map(actions);
        allowed.any(|pattern| matches(pattern, action))
    };
    for forbidden in ["iam:PassRole", "iam:CreateRole", "sts:AssumeRole"] {
        assert!(!within(forbidden), "{forbidden}");
    }
    for template in [machines(), control(&LIMITS)] {
        for (name, role) in of_type(&template, "AWS::IAM::Role") {
            let role = &role["Properties"];
            let by = &role["PermissionsBoundary"]["Fn::ImportValue"];
            assert_eq!(by, "pipe-boundary", "{name}");
            // What the boundary leaves out would fail only on AWS.
            for policy in role["Policies"].as_array().into_iter().flatten() {
                for action in statements(policy).iter().flat_map(actions) {
                    assert!(within(action), "{name}: {action}");
                }
            }
        }
    }
}

#[test]
fn only_the_main_branch_of_the_repository_can_deploy() {
    let template = the_deployer();
    let role = &template["Resources"]["Pipeline"]["Properties"];
    let trust = role["AssumeRolePolicyDocument"]["Statement"].as_array();
    let [trust] = &trust.unwrap()[..] else {
        panic!("one way in")
    };
    let github = "token.actions.githubusercontent.com";
    let expect = serde_json::json!({ "StringEquals": {
        format!("{github}:aud"): "sts.amazonaws.com",
        format!("{github}:sub"): "repo:someone@1/pipe@2:ref:refs/heads/main",
    }});
    assert_eq!(trust["Condition"], expect);
    // It changes nothing but through CloudFormation, and not its own stack.
    for statement in statements(&role["Policies"][0]) {
        let itself = statement["Resource"].to_string().contains("deployer");
        for action in actions(statement) {
            assert!(!action.contains('*'), "{action}");
            if itself {
                assert_eq!(action, "cloudformation:DescribeStacks");
            }
            if action.starts_with("iam:") {
                assert_eq!(action, "iam:PassRole");
                assert_eq!(statement["Resource"]["Fn::GetAtt"][0], "Changer");
            }
        }
    }
}

#[test]
fn the_pipeline_cannot_make_a_role_without_the_boundary() {
    let template = the_deployer();
    let role = &template["Resources"]["Changer"]["Properties"];
    // Each could give a role more, or take what bounds it.
    let mut risky = BTreeSet::from([
        "iam:AttachRolePolicy",
        "iam:CreateRole",
        "iam:PutRolePermissionsBoundary",
        "iam:PutRolePolicy",
    ]);
    for statement in statements(&role["Policies"][0]) {
        for action in actions(statement).filter(|a| a.starts_with("iam:")) {
            assert!(!action.contains('*'), "{action}");
            assert_ne!(action, "iam:DeleteRolePermissionsBoundary");
            let on = statement["Resource"].to_string();
            assert!(!on.contains("deployer") && on != "\"*\"", "{action}: {on}");
            if risky.remove(action) {
                let by = &statement["Condition"]["StringEquals"]["iam:PermissionsBoundary"];
                assert_eq!(by["Ref"], "Boundary", "{action}");
            }
        }
    }
    assert!(risky.is_empty(), "{risky:?}");
}

#[test]
fn policies_fit_in_what_aws_takes() {
    let template = the_deployer();
    let resources = &template["Resources"];
    let size = |policy: &Value| policy["PolicyDocument"].to_string().len();
    assert!(size(&resources["Boundary"]["Properties"]) < 6144);
    for name in ["Changer", "Pipeline"] {
        let policy = &resources[name]["Properties"]["Policies"][0];
        assert!(size(policy) < 10_240, "{name}");
    }
    // It's sent directly, as there's no bucket when it's first made.
    assert!(format!("{template:#}").len() < 51_200);
}

#[test]
fn a_provider_that_is_there_already_is_left_alone() {
    let template = deployer(SUBJECT, "{}", false);
    let resources = template["Resources"].as_object().unwrap();
    assert!(!resources.contains_key("Provider"));
    assert!(resources["Pipeline"].get("DependsOn").is_none());
    assert_eq!(
        the_deployer()["Resources"]["Pipeline"]["DependsOn"],
        "Provider"
    );
}

#[test]
fn only_what_answers_machines_can_read_secrets_for_jobs() {
    let theirs = |text: &str| text.contains("secret:pipe/");
    let control = control(&LIMITS);
    for (name, role) in of_type(&control, "AWS::IAM::Role") {
        let text = role.to_string();
        assert_eq!(theirs(&text), name == "WorkerRole", "{name}");
        if name == "WorkerRole" {
            // Nor can it read the platform's own.
            assert!(!text.contains("github-") && !text.contains("web-sign-in"));
        }
    }
    let template = the_deployer();
    for (name, role) in of_type(&template, "AWS::IAM::Role") {
        assert!(!theirs(&role.to_string()), "{name}");
    }
    let boundary = template["Resources"]["Boundary"].to_string();
    assert!(theirs(&boundary));
}

#[test]
fn nothing_acts_once_it_is_off() {
    let (on, mut off) = (control(&LIMITS), control(&LIMITS));
    turn_off(&mut off);
    for (kind, setting, value) in [
        (
            "AWS::Lambda::Function",
            "ReservedConcurrentExecutions",
            json!(0),
        ),
        ("AWS::Lambda::EventSourceMapping", "Enabled", json!(false)),
        ("AWS::Events::Rule", "State", json!("DISABLED")),
    ] {
        for (name, resource) in of_type(&off, kind) {
            assert_eq!(resource["Properties"][setting], value, "{name}");
        }
        for (name, resource) in of_type(&on, kind) {
            assert_eq!(resource["Properties"][setting], Value::Null, "{name}");
        }
    }
    // AWS refuses one that is over what its function may have.
    for (name, source) in of_type(&off, "AWS::Lambda::EventSourceMapping") {
        assert_eq!(source["Properties"]["ScalingConfig"], json!({}), "{name}");
    }
    // Nothing goes, or it would lose what it's connected to.
    let names = |t: &Value| -> Vec<String> {
        t["Resources"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    };
    assert_eq!(names(&on), names(&off));
}
