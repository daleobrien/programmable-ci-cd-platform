//! What has to be true of the templates, whatever is in them.

use std::collections::BTreeSet;

use infrastructure::{FROM_MACHINES, Limits, budget, control, machines, storage};
use serde_json::Value;

const LIMITS: Limits = Limits {
    jobs: 8,
    jobs_per_run: 4,
    cpus: 128,
    job_hours: 30,
};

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
    for template in [budget(), storage(), machines(), control(&LIMITS)] {
        assert!(!has_null(&template));
    }
}

#[test]
fn control_imports_only_what_storage_exports() {
    let mut exported = BTreeSet::new();
    each(&storage()["Outputs"], "Export", &mut |e| {
        exported.insert(e["Name"].as_str().unwrap().to_string());
    });
    let mut imported = BTreeSet::new();
    each(&control(&LIMITS), "Fn::ImportValue", &mut |name| {
        imported.insert(name.as_str().unwrap().to_string());
    });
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
fn only_machines_call_the_api_unsigned() {
    for (name, route) in of_type(&control(&LIMITS), "AWS::ApiGatewayV2::Route") {
        let route = &route["Properties"];
        let key = route["RouteKey"].as_str().unwrap();
        let (kind, function) = match key.contains(" /worker/") {
            true => ("NONE", "HttpToWorker"),
            false => ("AWS_IAM", "HttpToApi"),
        };
        assert_eq!(route["AuthorizationType"], kind, "{name}");
        let target = route["Target"]["Fn::Sub"].as_str().unwrap();
        assert!(target.contains(function), "{name}");
    }
}

#[test]
fn nothing_is_kept_or_runs_for_ever() {
    let template = control(&LIMITS);
    for (name, log) in of_type(&template, "AWS::Logs::LogGroup") {
        assert!(log["Properties"]["RetentionInDays"].is_u64(), "{name}");
    }
    // Longer than every try at a job, so that the job's own limit comes first.
    let limit = definition(&template)["TimeoutSeconds"].as_u64().unwrap();
    assert_eq!(limit, 11 * 31 * 3600);
    for (_, bucket) in of_type(&storage(), "AWS::S3::Bucket") {
        assert!(bucket["Properties"]["LifecycleConfiguration"].is_object());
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
