//! The stack that lets this repository's pipeline deploy the others.
//!
//! Only `pipe-aws install` changes it, with a person's own credentials. The
//! pipeline can't, so it can't give itself more than it has here.

use limits::SECRETS;
use serde_json::{Value, json};

use crate::{GITHUB_HOOK, GITHUB_KEY, NAME, WEB_SIGN_IN, export};

const GITHUB: &str = "token.actions.githubusercontent.com";

/// The only branch that deploys.
const BRANCH: &str = "main";

/// Enough to wait for new images. What CloudFormation is doing goes on
/// without it.
const SESSION_SECONDS: u32 = 2 * 60 * 60;

/// The stacks that the pipeline deploys.
const DEPLOYED: [&str; 4] = ["budget", "storage", "machines", "control"];

/// What a role in the other stacks must have, so that it can never do more
/// than this stack says.
pub(crate) fn boundary() -> Value {
    crate::import("boundary")
}

/// An ARN with the account and so on filled in.
fn sub(arn: &str) -> Value {
    json!({ "Fn::Sub": arn })
}

/// Something in this account and region.
fn here(service: &str, resource: &str) -> Value {
    sub(&format!(
        "arn:${{AWS::Partition}}:{service}:${{AWS::Region}}:${{AWS::AccountId}}:{resource}"
    ))
}

/// Something in this account that has no region.
fn global(service: &str, resource: &str) -> Value {
    sub(&format!(
        "arn:${{AWS::Partition}}:{service}::${{AWS::AccountId}}:{resource}"
    ))
}

fn s3(path: &str) -> Value {
    sub(&format!("arn:${{AWS::Partition}}:s3:::{path}"))
}

/// Those that people give for their jobs.
pub fn job_secrets() -> Value {
    here("secretsmanager", &format!("secret:{SECRETS}*"))
}

/// The secrets that the platform has.
fn secrets() -> Value {
    let named = |name: &str| here("secretsmanager", &format!("secret:{name}-*"));
    json!([GITHUB_KEY, GITHUB_HOOK, WEB_SIGN_IN].map(named))
}

fn allow(actions: &[&str], resources: Value) -> Value {
    json!({ "Effect": "Allow", "Action": actions, "Resource": resources })
}

fn when(mut statement: Value, condition: Value) -> Value {
    statement["Condition"] = condition;
    statement
}

fn document(statements: &[Value]) -> Value {
    json!({ "Version": "2012-10-17", "Statement": statements })
}

/// `subject` is how GitHub names the repository in its tokens. `settings` is
/// kept as it is, for the pipeline to read. An account can have only one
/// provider for GitHub, so there may be one already.
pub fn deployer(subject: &str, settings: &str, make_provider: bool) -> Value {
    let provider = global("iam", &format!("oidc-provider/{GITHUB}"));
    let mut resources = json!({
        "Boundary": {
            "Type": "AWS::IAM::ManagedPolicy",
            "Properties": {
                "Description": "The most that a role of pipe's can do",
                "PolicyDocument": document(&most_a_role_can_do()),
            },
        },
        // CloudFormation uses this to change the other stacks. The pipeline
        // can't use it for anything else.
        "Changer": {
            "Type": "AWS::IAM::Role",
            "Properties": {
                "AssumeRolePolicyDocument": document(&[json!({
                    "Effect": "Allow",
                    "Principal": { "Service": "cloudformation.amazonaws.com" },
                    "Action": "sts:AssumeRole",
                })]),
                "Policies": [{
                    "PolicyName": "the-other-stacks",
                    "PolicyDocument": document(&change_the_stacks()),
                }],
            },
        },
        "Pipeline": {
            "Type": "AWS::IAM::Role",
            "Properties": {
                "MaxSessionDuration": SESSION_SECONDS,
                "AssumeRolePolicyDocument": document(&[json!({
                    "Effect": "Allow",
                    "Principal": { "Federated": provider },
                    "Action": "sts:AssumeRoleWithWebIdentity",
                    // Exact, so no other repository, branch or pull request.
                    "Condition": { "StringEquals": {
                        format!("{GITHUB}:aud"): "sts.amazonaws.com",
                        format!("{GITHUB}:sub"): format!("{subject}:ref:refs/heads/{BRANCH}"),
                    }},
                })]),
                "Policies": [{
                    "PolicyName": "ask-for-changes",
                    "PolicyDocument": document(&ask_for_changes()),
                }],
            },
        },
    });
    if make_provider {
        resources["Provider"] = json!({
            "Type": "AWS::IAM::OIDCProvider",
            "Properties": {
                "Url": format!("https://{GITHUB}"),
                "ClientIdList": ["sts.amazonaws.com"],
            },
        });
        // AWS checks that the provider is there.
        resources["Pipeline"]["DependsOn"] = json!("Provider");
    }
    json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "pipe: lets its repository deploy the other stacks",
        "Resources": resources,
        "Outputs": {
            "Boundary": export("boundary", json!({ "Ref": "Boundary" })),
            "Changer": { "Value": { "Fn::GetAtt": ["Changer", "Arn"] } },
            "Pipeline": { "Value": { "Fn::GetAtt": ["Pipeline", "Arn"] } },
            "Settings": { "Value": settings },
        },
    })
}

/// What the pipeline does itself: upload programs, and have CloudFormation do
/// the rest.
fn ask_for_changes() -> Vec<Value> {
    let stacks: Vec<Value> = DEPLOYED
        .iter()
        .map(|name| {
            // Any region, as the budget is in another.
            sub(&format!(
                "arn:${{AWS::Partition}}:cloudformation:*:${{AWS::AccountId}}:stack/{NAME}-{name}/*"
            ))
        })
        .collect();
    let itself = here("cloudformation", &format!("stack/{NAME}-deployer/*"));
    let actions = [
        "cloudformation:CreateChangeSet",
        "cloudformation:DeleteChangeSet",
        "cloudformation:DescribeChangeSet",
        "cloudformation:DescribeStackEvents",
        "cloudformation:DescribeStacks",
        "cloudformation:ExecuteChangeSet",
        "cloudformation:TagResource",
    ];
    vec![
        allow(&actions, json!(stacks)),
        // Its settings.
        allow(&["cloudformation:DescribeStacks"], itself),
        allow(
            &[
                "cloudformation:GetTemplateSummary",
                "cloudformation:ListExports",
                "cloudformation:ListStacks",
            ],
            json!("*"),
        ),
        when(
            allow(
                &["iam:PassRole"],
                json!({ "Fn::GetAtt": ["Changer", "Arn"] }),
            ),
            json!({ "StringEquals": { "iam:PassedToService": "cloudformation.amazonaws.com" } }),
        ),
        allow(&["s3:ListBucket"], s3(&format!("{NAME}-storage-*"))),
        allow(
            &["s3:GetObject", "s3:PutObject"],
            json!(
                ["functions", "workers", "templates"]
                    .map(|folder| s3(&format!("{NAME}-storage-*/{folder}/*")))
            ),
        ),
    ]
}

/// What it takes to make, change and delete everything in the other stacks.
/// Names are the ones that CloudFormation gives, which start with the stack's
/// where a service lets it.
fn change_the_stacks() -> Vec<Value> {
    let control = format!("{NAME}-control-*");
    let kept = format!("{NAME}-storage-*");
    let made = format!("{NAME}-machines-*");
    let roles = json!([
        global("iam", &format!("role/{control}")),
        global("iam", &format!("role/{made}")),
    ]);
    let bounded = json!({ "StringEquals": { "iam:PermissionsBoundary": { "Ref": "Boundary" } } });
    let builder = "role/aws-service-role/imagebuilder.amazonaws.com/*";
    vec![
        // Roles first, as they are what could give more away. Each must have
        // the boundary, and nothing here takes one off.
        when(
            allow(
                &[
                    "iam:AttachRolePolicy",
                    "iam:CreateRole",
                    "iam:DeleteRolePolicy",
                    "iam:DetachRolePolicy",
                    "iam:PutRolePermissionsBoundary",
                    "iam:PutRolePolicy",
                ],
                roles.clone(),
            ),
            bounded,
        ),
        allow(
            &[
                "iam:DeleteRole",
                "iam:GetRole",
                "iam:GetRolePolicy",
                "iam:ListAttachedRolePolicies",
                "iam:ListInstanceProfilesForRole",
                "iam:ListRolePolicies",
                "iam:ListRoleTags",
                "iam:TagRole",
                "iam:UntagRole",
                "iam:UpdateAssumeRolePolicy",
                "iam:UpdateRole",
                "iam:UpdateRoleDescription",
            ],
            roles.clone(),
        ),
        when(
            allow(&["iam:PassRole"], roles),
            json!({ "StringEquals": { "iam:PassedToService": [
                "ec2.amazonaws.com",
                "imagebuilder.amazonaws.com",
                "lambda.amazonaws.com",
                "states.amazonaws.com",
            ]}}),
        ),
        allow(
            &[
                "iam:CreatePolicy",
                "iam:CreatePolicyVersion",
                "iam:DeletePolicy",
                "iam:DeletePolicyVersion",
                "iam:GetPolicy",
                "iam:GetPolicyVersion",
                "iam:ListEntitiesForPolicy",
                "iam:ListPolicyTags",
                "iam:ListPolicyVersions",
                "iam:TagPolicy",
                "iam:UntagPolicy",
            ],
            global("iam", &format!("policy/{control}")),
        ),
        allow(
            &[
                "iam:AddRoleToInstanceProfile",
                "iam:CreateInstanceProfile",
                "iam:DeleteInstanceProfile",
                "iam:GetInstanceProfile",
                "iam:RemoveRoleFromInstanceProfile",
                "iam:TagInstanceProfile",
                "iam:UntagInstanceProfile",
            ],
            global("iam", &format!("instance-profile/{made}")),
        ),
        allow(
            &["iam:CreateServiceLinkedRole", "iam:GetRole"],
            global("iam", builder),
        ),
        // Only what has the platform's name.
        allow(
            &[
                "cloudwatch:*",
                "dynamodb:*",
                "ecr:*",
                "events:*",
                "imagebuilder:*",
                "lambda:*",
                "logs:*",
                "s3:*",
                "sns:*",
                "sqs:*",
            ],
            json!([
                here("cloudwatch", &format!("alarm:{control}")),
                here("dynamodb", &format!("table/{kept}")),
                here("ecr", &format!("repository/{NAME}/*")),
                here("events", &format!("rule/{control}")),
                here("imagebuilder", &format!("*/{NAME}-*")),
                here("lambda", &format!("function:{control}")),
                here("logs", &format!("log-group:{control}")),
                here("logs", &format!("log-group:/aws/imagebuilder/{NAME}-*")),
                here("sns", &control),
                here("sqs", &control),
                s3(&kept),
            ]),
        ),
        // Never to read what is in it.
        allow(
            &[
                "secretsmanager:CreateSecret",
                "secretsmanager:DeleteSecret",
                "secretsmanager:DescribeSecret",
                "secretsmanager:TagResource",
                "secretsmanager:UntagResource",
                "secretsmanager:UpdateSecret",
            ],
            secrets(),
        ),
        // These have names that say nothing of the stack.
        allow(
            &["apigateway:*", "budgets:*", "states:*"],
            json!([
                sub("arn:${AWS::Partition}:apigateway:${AWS::Region}::/*"),
                global("budgets", "budget/*"),
                here("states", "stateMachine:Job-*"),
            ]),
        ),
        when(
            allow(
                &[
                    "ec2:AssociateRouteTable",
                    "ec2:AttachInternetGateway",
                    "ec2:AuthorizeSecurityGroup*",
                    "ec2:CreateInternetGateway",
                    "ec2:CreateLaunchTemplate*",
                    "ec2:CreateRoute*",
                    "ec2:CreateSecurityGroup",
                    "ec2:CreateSubnet",
                    "ec2:CreateTags",
                    "ec2:CreateVpc",
                    "ec2:CreateVpcEndpoint",
                    "ec2:DeleteInternetGateway",
                    "ec2:DeleteLaunchTemplate*",
                    "ec2:DeleteRoute*",
                    "ec2:DeleteSecurityGroup",
                    "ec2:DeleteSubnet",
                    "ec2:DeleteTags",
                    "ec2:DeleteVpc",
                    "ec2:DeleteVpcEndpoints",
                    "ec2:Describe*",
                    "ec2:DetachInternetGateway",
                    "ec2:DisassociateRouteTable",
                    "ec2:ModifyLaunchTemplate",
                    "ec2:ModifySecurityGroup*",
                    "ec2:ModifySubnetAttribute",
                    "ec2:ModifyVpcAttribute",
                    "ec2:ModifyVpcEndpoint",
                    "ec2:ReplaceRoute*",
                    "ec2:RevokeSecurityGroup*",
                    "ec2:UpdateSecurityGroupRuleDescriptions*",
                ],
                json!("*"),
            ),
            json!({ "StringEquals": { "aws:RequestedRegion": { "Ref": "AWS::Region" } } }),
        ),
        // Can't be narrowed to one resource, or not by its name.
        allow(
            &[
                "autoscaling:DescribeAutoScalingGroups",
                "cloudwatch:DescribeAlarms",
                "ecr:DescribeRepositories",
                "imagebuilder:List*",
                "inspector2:BatchGetAccountStatus",
                "lambda:*EventSourceMapping*",
                "lambda:ListTags",
                "lambda:TagResource",
                "lambda:UntagResource",
                "logs:DescribeLogGroups",
                "sns:GetSubscriptionAttributes",
                "sns:SetSubscriptionAttributes",
                "sns:Unsubscribe",
                "states:ListStateMachines",
                "states:ValidateStateMachineDefinition",
            ],
            json!("*"),
        ),
        // Where AWS lists Ubuntu's images.
        allow(
            &["ssm:GetParameter", "ssm:GetParameters"],
            sub("arn:${AWS::Partition}:ssm:${AWS::Region}::parameter/aws/service/*"),
        ),
    ]
}

/// Everything that the functions, the state machine and the image builder do.
/// Each has a policy of its own that allows less. There is nothing here about
/// IAM, so no role can make or become another.
fn most_a_role_can_do() -> Vec<Value> {
    let control = format!("{NAME}-control-*");
    let kept = format!("{NAME}-storage-*");
    vec![
        allow(
            &[
                "dynamodb:DeleteItem",
                "dynamodb:GetItem",
                "dynamodb:PutItem",
                "dynamodb:Query",
                "dynamodb:UpdateItem",
            ],
            here("dynamodb", &format!("table/{kept}")),
        ),
        allow(&["s3:GetObject", "s3:PutObject"], s3(&format!("{kept}/*"))),
        allow(&["s3:GetObject"], s3("ec2imagebuilder*")),
        allow(&["secretsmanager:GetSecretValue"], secrets()),
        allow(&["secretsmanager:GetSecretValue"], job_secrets()),
        allow(
            &[
                "sqs:DeleteMessage",
                "sqs:GetQueueAttributes",
                "sqs:ReceiveMessage",
                "sqs:SendMessage",
            ],
            here("sqs", &control),
        ),
        allow(
            &["lambda:InvokeFunction"],
            here("lambda", &format!("function:{control}")),
        ),
        allow(
            &["states:StartExecution"],
            here("states", "stateMachine:Job-*"),
        ),
        allow(
            &[
                "logs:CreateLogGroup",
                "logs:CreateLogStream",
                "logs:GetLogEvents",
                "logs:PutLogEvents",
            ],
            json!([
                here("logs", &format!("log-group:{control}")),
                here("logs", "log-group:/aws/imagebuilder/*"),
            ]),
        ),
        allow(
            &[
                "ec2:CreateSnapshot",
                "ec2:CreateTags",
                "ec2:DeleteSnapshot",
                "ec2:DeleteTags",
                "ec2:DeregisterImage",
                "ec2:Describe*",
                "ec2:DisableImage*",
                "ec2:EnableImage",
                "ec2:EnableImageDeprecation",
                "ec2:RunInstances",
                "ec2:TerminateInstances",
                "states:SendTaskHeartbeat",
                "states:SendTaskSuccess",
                // The rest is for AWS's own policies for building images.
                "ec2messages:*",
                "ecr:BatchDeleteImage",
                "ecr:BatchGetImage",
                "imagebuilder:DeleteImage",
                "imagebuilder:GetComponent",
                "imagebuilder:GetMarketplaceResource",
                "ssm:Describe*",
                "ssm:Get*",
                "ssm:List*",
                "ssm:Put*",
                "ssm:Update*Association*",
                "ssm:UpdateInstanceInformation",
                "ssmmessages:*",
                "tag:GetResources",
            ],
            json!("*"),
        ),
        when(
            allow(&["kms:Decrypt"], json!("*")),
            json!({ "ForAnyValue:StringEquals": { "aws:CalledVia": "imagebuilder.amazonaws.com" } }),
        ),
    ]
}
