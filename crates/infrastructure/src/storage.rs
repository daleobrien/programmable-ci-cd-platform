//! The stacks that keep things, and that watch the bill.

use serde_json::{Value, json};

use limits::{DAYS_SOURCES_ARE_KEPT, KEPT_DAYS};

use crate::{
    DAYS_CACHES_ARE_KEPT, DAYS_CHECKPOINTS_ARE_KEPT, DAYS_PIPELINES_ARE_KEPT, GITHUB_HOOK,
    GITHUB_KEY, NAME, WEB_SIGN_IN, export,
};

pub fn budget() -> Value {
    let notice = |kind: &str, percent: u32| {
        json!({
            "Notification": {
                "NotificationType": kind,
                "ComparisonOperator": "GREATER_THAN",
                "Threshold": percent,
                "ThresholdType": "PERCENTAGE",
            },
            "Subscribers": [{ "SubscriptionType": "EMAIL", "Address": { "Ref": "AlertEmail" } }],
        })
    };
    json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "pipe: warns about spending in this account",
        "Parameters": {
            "AlertEmail": { "Type": "String" },
            "MonthlyDollars": { "Type": "Number", "MinValue": 1 },
        },
        "Resources": {
            "Budget": {
                "Type": "AWS::Budgets::Budget",
                "Properties": {
                    // The whole account's, so nothing escapes it by having
                    // no tag.
                    "Budget": {
                        "BudgetType": "COST",
                        "TimeUnit": "MONTHLY",
                        "BudgetLimit": { "Amount": { "Ref": "MonthlyDollars" }, "Unit": "USD" },
                    },
                    "NotificationsWithSubscribers": [
                        notice("ACTUAL", 50),
                        notice("ACTUAL", 80),
                        notice("ACTUAL", 100),
                        notice("FORECASTED", 100),
                    ],
                },
            },
        },
    })
}

pub fn storage() -> Value {
    let expire = |prefix: &str, days: u64| {
        json!({
            "Id": prefix.trim_end_matches('/').replace('/', "-"),
            "Status": "Enabled",
            "Prefix": prefix,
            "ExpirationInDays": days,
        })
    };
    let mut rules = vec![
        expire("pipelines/", DAYS_PIPELINES_ARE_KEPT),
        expire("sources/", DAYS_SOURCES_ARE_KEPT),
        // From when a job last left it there, which most do.
        expire("caches/", DAYS_CACHES_ARE_KEPT),
        expire("checkpoints/", DAYS_CHECKPOINTS_ARE_KEPT),
        // Only wanted while a stack is being changed.
        expire("templates/", DAYS_SOURCES_ARE_KEPT),
        json!({
            "Id": "unfinished-uploads",
            "Status": "Enabled",
            "AbortIncompleteMultipartUpload": { "DaysAfterInitiation": 7 },
        }),
    ];
    // Each output goes under the number of days that it's kept.
    rules.extend(KEPT_DAYS.map(|days| expire(&format!("outputs/{days}/"), days)));
    let attribute = |name: &str| json!({ "AttributeName": name, "AttributeType": "S" });
    let key = |hash: &str, range: &str| {
        json!([
            { "AttributeName": hash, "KeyType": "HASH" },
            { "AttributeName": range, "KeyType": "RANGE" },
        ])
    };
    json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "pipe: what is kept",
        "Resources": {
            "Table": {
                "Type": "AWS::DynamoDB::Table",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Retain",
                "Properties": {
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [
                        attribute("pk"), attribute("sk"), attribute("active"), attribute("created"),
                        attribute("listed"),
                    ],
                    "KeySchema": key("pk", "sk"),
                    // Only active runs have `active`.
                    "GlobalSecondaryIndexes": [
                        {
                            "IndexName": "active",
                            "KeySchema": key("active", "created"),
                            "Projection": { "ProjectionType": "KEYS_ONLY" },
                        },
                        // Every run has `listed`, and what a list says of it.
                        {
                            "IndexName": "runs",
                            "KeySchema": key("listed", "created"),
                            "Projection": {
                                "ProjectionType": "INCLUDE",
                                "NonKeyAttributes": [
                                    "status", "pipeline", "commit", "branch", "project",
                                    "ended", "origin",
                                ],
                            },
                        },
                    ],
                },
            },
            "Bucket": {
                "Type": "AWS::S3::Bucket",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Retain",
                "Properties": {
                    "BucketEncryption": {
                        "ServerSideEncryptionConfiguration": [{
                            "ServerSideEncryptionByDefault": { "SSEAlgorithm": "AES256" },
                        }],
                    },
                    "PublicAccessBlockConfiguration": {
                        "BlockPublicAcls": true,
                        "BlockPublicPolicy": true,
                        "IgnorePublicAcls": true,
                        "RestrictPublicBuckets": true,
                    },
                    "OwnershipControls": { "Rules": [{ "ObjectOwnership": "BucketOwnerEnforced" }] },
                    "LifecycleConfiguration": { "Rules": rules },
                },
            },
            // Empty until `pipe-aws github` puts a key in it. The name starts
            // with this one, which is how roles are held to it.
            GITHUB_KEY: {
                "Type": "AWS::SecretsManager::Secret",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Retain",
                "Properties": { "Description": "pipe: the key of its GitHub App" },
            },
            GITHUB_HOOK: {
                "Type": "AWS::SecretsManager::Secret",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Retain",
                "Properties": { "Description": "pipe: what GitHub signs its webhook with" },
            },
            WEB_SIGN_IN: {
                "Type": "AWS::SecretsManager::Secret",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Retain",
                "Properties": { "Description": "pipe: who may look at its pages" },
            },
            "BucketPolicy": {
                "Type": "AWS::S3::BucketPolicy",
                "Properties": {
                    "Bucket": { "Ref": "Bucket" },
                    "PolicyDocument": { "Version": "2012-10-17", "Statement": [{
                        "Sid": "OnlyEncryptedConnections",
                        "Effect": "Deny",
                        "Principal": "*",
                        "Action": "s3:*",
                        "Resource": [
                            { "Fn::GetAtt": ["Bucket", "Arn"] },
                            { "Fn::Sub": "${Bucket.Arn}/*" },
                        ],
                        "Condition": { "Bool": { "aws:SecureTransport": "false" } },
                    }]},
                },
            },
            "Images": {
                "Type": "AWS::ECR::Repository",
                "DeletionPolicy": "Delete",
                "UpdateReplacePolicy": "Retain",
                "Properties": {
                    "RepositoryName": format!("{NAME}/images"),
                    "ImageTagMutability": "IMMUTABLE",
                    "ImageScanningConfiguration": { "ScanOnPush": true },
                    "EmptyOnDelete": true,
                    "LifecyclePolicy": { "LifecyclePolicyText": json!({ "rules": [{
                        "rulePriority": 1,
                        "description": "Images nothing names any more",
                        "selection": {
                            "tagStatus": "untagged",
                            "countType": "sinceImagePushed",
                            "countUnit": "days",
                            "countNumber": 14,
                        },
                        "action": { "type": "expire" },
                    }]}).to_string() },
                },
            },
        },
        "Outputs": {
            "Table": export("table", json!({ "Ref": "Table" })),
            "TableArn": export("table-arn", json!({ "Fn::GetAtt": ["Table", "Arn"] })),
            GITHUB_KEY: export("github-key", json!({ "Ref": GITHUB_KEY })),
            GITHUB_HOOK: export("github-hook", json!({ "Ref": GITHUB_HOOK })),
            WEB_SIGN_IN: export("web-sign-in", json!({ "Ref": WEB_SIGN_IN })),
            "Bucket": export("bucket", json!({ "Ref": "Bucket" })),
            "BucketArn": export("bucket-arn", json!({ "Fn::GetAtt": ["Bucket", "Arn"] })),
        },
    })
}
