//! What has to be true of the templates, whatever is in them.

use std::collections::BTreeSet;

use infrastructure::{Limits, budget, control, storage};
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
    for template in [budget(), storage(), control(&LIMITS)] {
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
fn no_role_can_do_or_reach_everything() {
    let template = control(&LIMITS);
    let mut statements = 0;
    for (name, role) in of_type(&template, "AWS::IAM::Role") {
        let role = &role["Properties"];
        assert_eq!(role["ManagedPolicyArns"], Value::Null, "{name}");
        each(&role["Policies"], "Statement", &mut |all| {
            for statement in all.as_array().unwrap() {
                statements += 1;
                assert_ne!(statement["Resource"], "*", "{name}");
                for action in statement["Action"].as_array().unwrap() {
                    let action = action.as_str().unwrap();
                    assert!(!action.contains('*'), "{name}: {action}");
                }
            }
        });
    }
    assert!(statements > 10);
}

#[test]
fn nobody_calls_the_api_unsigned() {
    for (name, route) in of_type(&control(&LIMITS), "AWS::ApiGatewayV2::Route") {
        assert_eq!(
            route["Properties"]["AuthorizationType"], "AWS_IAM",
            "{name}"
        );
    }
}

#[test]
fn nothing_is_kept_or_runs_for_ever() {
    let template = control(&LIMITS);
    for (name, log) in of_type(&template, "AWS::Logs::LogGroup") {
        assert!(log["Properties"]["RetentionInDays"].is_u64(), "{name}");
    }
    // Longer than a job may take, so that the job's own limit comes first.
    assert_eq!(definition(&template)["TimeoutSeconds"], 31 * 3600);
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
    each(&job["States"], "Next", &mut |next| {
        named.insert(next.as_str().unwrap());
    });
    // None is missing, and none is never reached.
    assert_eq!(named, steps.keys().map(String::as_str).collect());
    // However a job goes, how it ended is written down.
    for (name, step) in steps.iter().filter(|(_, s)| s["Type"] == "Task") {
        let last = step["End"] == true;
        assert!(last || step["Catch"][0]["Next"] == "RecordResult", "{name}");
        assert!(step["Retry"].is_array(), "{name}");
    }
}
