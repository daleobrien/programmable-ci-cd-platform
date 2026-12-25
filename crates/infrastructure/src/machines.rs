//! What jobs' machines are made from.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::deployer::boundary;
use crate::{DAYS_LOGS_ARE_KEPT, NAME, arn};

/// Installs what is on every machine. It runs as root.
const TOOLS: &str = include_str!("tools.sh");

/// Where AWS lists Canonical's newest images. Minimal leaves out what is only
/// for people who log in, and starts sooner.
const BASE: &str = "/aws/service/canonical/ubuntu/server-minimal/24.04/stable/current";

/// Ubuntu's own images are 8 GB.
const IMAGE_GIB: u32 = 16;

struct Kind {
    /// In names of resources, and as Ubuntu calls it.
    name: &'static str,
    ubuntu: &'static str,
    /// What builds the image.
    builders: [&'static str; 2],
}

const KINDS: [Kind; 2] = [
    Kind {
        name: "Arm",
        ubuntu: "arm64",
        builders: ["m8g.large", "c8g.large"],
    },
    Kind {
        name: "X86",
        ubuntu: "amd64",
        builders: ["m7i-flex.large", "c7i.large"],
    },
];

pub fn machines() -> Value {
    let mut all = Map::new();
    let mut add = |name: String, kind: &str, properties: Value| {
        let resource = json!({ "Type": kind, "Properties": properties });
        let before = all.insert(name, resource);
        assert!(before.is_none(), "two resources with one name");
    };
    let named = |name: &str| json!([{ "Key": "Name", "Value": name }]);

    // Machines have addresses of their own, and nothing can connect to them.
    // The other way, a NAT gateway, costs more than the trial's whole budget.
    add(
        "Network".into(),
        "AWS::EC2::VPC",
        json!({
            "CidrBlock": "10.80.0.0/16",
            "EnableDnsSupport": true,
            "EnableDnsHostnames": true,
            "Tags": named(NAME),
        }),
    );
    let network = json!({ "Ref": "Network" });
    add(
        "Internet".into(),
        "AWS::EC2::InternetGateway",
        json!({ "Tags": named(NAME) }),
    );
    add(
        "NetworkToInternet".into(),
        "AWS::EC2::VPCGatewayAttachment",
        json!({ "VpcId": network, "InternetGatewayId": { "Ref": "Internet" } }),
    );
    add(
        "Routes".into(),
        "AWS::EC2::RouteTable",
        json!({ "VpcId": network, "Tags": named(NAME) }),
    );
    add(
        "Out".into(),
        "AWS::EC2::Route",
        json!({
            "RouteTableId": { "Ref": "Routes" },
            "DestinationCidrBlock": "0.0.0.0/0",
            "GatewayId": { "Ref": "Internet" },
        }),
    );
    let subnets = ["A", "B", "C"].map(|zone| format!("Subnet{zone}"));
    for (n, name) in subnets.iter().enumerate() {
        add(
            name.clone(),
            "AWS::EC2::Subnet",
            json!({
                "VpcId": network,
                "CidrBlock": format!("10.80.{}.0/20", n * 16),
                "AvailabilityZone": { "Fn::Select": [n, { "Fn::GetAZs": "" }] },
                "MapPublicIpOnLaunch": true,
                "Tags": named(NAME),
            }),
        );
        add(
            format!("{name}Routes"),
            "AWS::EC2::SubnetRouteTableAssociation",
            json!({ "SubnetId": { "Ref": name }, "RouteTableId": { "Ref": "Routes" } }),
        );
    }
    // Free, and keeps files off the internet.
    add(
        "Storage".into(),
        "AWS::EC2::VPCEndpoint",
        json!({
            "VpcId": network,
            "VpcEndpointType": "Gateway",
            "ServiceName": { "Fn::Sub": "com.amazonaws.${AWS::Region}.s3" },
            "RouteTableIds": [{ "Ref": "Routes" }],
        }),
    );
    let web = |port: u32| json!({ "IpProtocol": "tcp", "FromPort": port, "ToPort": port, "CidrIp": "0.0.0.0/0" });
    add(
        "OnlyOut".into(),
        "AWS::EC2::SecurityGroup",
        json!({
            "GroupDescription": "Lets machines reach the web, and nothing reach them",
            "VpcId": network,
            "SecurityGroupIngress": [],
            "SecurityGroupEgress": [web(80), web(443)],
        }),
    );

    // It has no instance profile, so a machine has no AWS credentials.
    add(
        "Template".into(),
        "AWS::EC2::LaunchTemplate",
        json!({
            "LaunchTemplateData": {
                "InstanceInitiatedShutdownBehavior": "terminate",
                "SecurityGroupIds": [{ "Fn::GetAtt": ["OnlyOut", "GroupId"] }],
                "MetadataOptions": {
                    "HttpEndpoint": "enabled",
                    "HttpTokens": "required",
                    "HttpPutResponseHopLimit": 1,
                },
            },
        }),
    );

    images(&mut add);

    let id = |resource: &str, id: &str| json!({ "Value": { "Fn::GetAtt": [resource, id] } });
    let subnets = subnets.map(|name| json!({ "Ref": name }));
    json!({
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": "pipe: what jobs' machines are made from",
        "Resources": all,
        "Outputs": {
            "LaunchTemplate": { "Value": { "Ref": "Template" } },
            "SecurityGroup": id("OnlyOut", "GroupId"),
            "Subnets": { "Value": { "Fn::Join": [",", subnets] } },
            "ImageArm": id("ImageArm", "ImageId"),
            "ImageX86": id("ImageX86", "ImageId"),
        },
    })
}

/// The images. Making the stack builds them, on a machine for each, and
/// changing what is in them builds them again.
fn images(add: &mut impl FnMut(String, &str, Value)) {
    let assume = |service: &str| {
        json!({ "Version": "2012-10-17", "Statement": [{
            "Effect": "Allow",
            "Principal": { "Service": service },
            "Action": "sts:AssumeRole",
        }]})
    };
    let policy = |name: &str| json!({ "Fn::Sub": format!("arn:${{AWS::Partition}}:iam::aws:policy/{name}") });
    add(
        "BuilderRole".into(),
        "AWS::IAM::Role",
        json!({
            "AssumeRolePolicyDocument": assume("ec2.amazonaws.com"),
            "PermissionsBoundary": boundary(),
            "ManagedPolicyArns": [
                policy("EC2InstanceProfileForImageBuilder"),
                policy("AmazonSSMManagedInstanceCore"),
            ],
        }),
    );
    add(
        "BuilderProfile".into(),
        "AWS::IAM::InstanceProfile",
        json!({ "Roles": [{ "Ref": "BuilderRole" }] }),
    );
    add(
        "CleanerRole".into(),
        "AWS::IAM::Role",
        json!({
            "AssumeRolePolicyDocument": assume("imagebuilder.amazonaws.com"),
            "PermissionsBoundary": boundary(),
            "ManagedPolicyArns": [policy("service-role/EC2ImageBuilderLifecycleExecutionPolicy")],
        }),
    );

    let step = |name: &str, script: &str| {
        json!({
            "name": name,
            "action": "ExecuteBash",
            "inputs": { "commands": [script] },
        })
    };
    // JSON is YAML too, which is what it has to be.
    let tools = json!({
        "schemaVersion": 1.0,
        "phases": [{ "name": "build", "steps": [step("Install", TOOLS)] }],
    });
    let tools = tools.to_string();
    // Neither a component nor a recipe can change, so a new one needs a new
    // name. That makes a new image, and then the old one is deleted.
    let hash: String = Sha256::digest(format!("{tools} {BASE} {IMAGE_GIB}"))
        .iter()
        .take(5)
        .map(|b| format!("{b:02x}"))
        .collect();
    add(
        "Tools".into(),
        "AWS::ImageBuilder::Component",
        json!({
            "Name": format!("{NAME}-tools-{hash}"),
            "Version": "1.0.0",
            "Platform": "Linux",
            "SupportedOsVersions": ["Ubuntu 24"],
            "Data": tools,
        }),
    );
    for Kind {
        name,
        ubuntu,
        builders,
    } in KINDS
    {
        let lower = name.to_lowercase();
        let parent = format!("ssm:{BASE}/{ubuntu}/hvm/ebs-gp3/ami-id");
        add(
            format!("Recipe{name}"),
            "AWS::ImageBuilder::ImageRecipe",
            json!({
                "Name": format!("{NAME}-{lower}-{hash}"),
                "Version": "1.0.0",
                "ParentImage": parent,
                "Components": [{ "ComponentArn": arn("Tools") }],
                "BlockDeviceMappings": [{
                    "DeviceName": "/dev/sda1",
                    "Ebs": {
                        "VolumeSize": IMAGE_GIB,
                        "VolumeType": "gp3",
                        "DeleteOnTermination": true,
                    },
                }],
                "WorkingDirectory": "/tmp",
            }),
        );
        add(
            format!("Builder{name}"),
            "AWS::ImageBuilder::InfrastructureConfiguration",
            json!({
                "Name": format!("{NAME}-{lower}"),
                "InstanceProfileName": { "Ref": "BuilderProfile" },
                "InstanceTypes": builders,
                "SubnetId": { "Ref": "SubnetA" },
                "SecurityGroupIds": [{ "Fn::GetAtt": ["OnlyOut", "GroupId"] }],
                "InstanceMetadataOptions": { "HttpTokens": "required" },
                "TerminateInstanceOnFailure": true,
            }),
        );
        // Image Builder would make its own, and keep it for ever. It may only
        // write to ones that start like this.
        add(
            format!("Builder{name}Log"),
            "AWS::Logs::LogGroup",
            json!({
                "LogGroupName": format!("/aws/imagebuilder/{NAME}-machines-{lower}"),
                "RetentionInDays": DAYS_LOGS_ARE_KEPT,
            }),
        );
        add(
            format!("Image{name}"),
            "AWS::ImageBuilder::Image",
            json!({
                "ImageRecipeArn": arn(&format!("Recipe{name}")),
                "InfrastructureConfigurationArn": arn(&format!("Builder{name}")),
                // The script checks what it installed. A second machine to
                // do that again would double the time.
                "ImageTestsConfiguration": { "ImageTestsEnabled": false },
                // A list of the image's packages, which takes minutes to make
                // and nothing reads.
                "EnhancedImageMetadataEnabled": false,
                "LoggingConfiguration": {
                    "LogGroupName": { "Ref": format!("Builder{name}Log") },
                },
                "DeletionSettings": { "ExecutionRole": arn("CleanerRole") },
            }),
        );
    }
}
