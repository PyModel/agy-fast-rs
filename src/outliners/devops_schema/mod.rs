//! Shell, Protobuf, GraphQL, Terraform/HCL, and Dockerfile outliners
//! (port of `src/tools/outliners/devops-schema.ts`).

mod graphql;
mod hcl_docker;
mod shell_proto;

pub use graphql::extract_graphql_symbols;
pub use hcl_docker::{extract_dockerfile_symbols, extract_terraform_symbols};
pub use shell_proto::{extract_proto_symbols, extract_shell_symbols};
