use std::sync::Arc;

use prost::Message;
use spanbolt_proto::longrunning as lro;
use spanbolt_proto::longrunning::operations_server::Operations;
use tonic::{Request, Response, Status};

use crate::emulator::Emulator;
use crate::page::page;

pub fn any(type_url: &str, msg: &impl Message) -> prost_types::Any {
    prost_types::Any {
        type_url: type_url.to_string(),
        value: msg.encode_to_vec(),
    }
}

/// A completed operation (every admin operation in spanbolt completes immediately).
pub fn done(
    name: String,
    metadata: prost_types::Any,
    response: prost_types::Any,
) -> lro::Operation {
    lro::Operation {
        name,
        metadata: Some(metadata),
        done: true,
        result: Some(lro::operation::Result::Response(response)),
    }
}

pub fn failed(name: String, metadata: prost_types::Any, status: &Status) -> lro::Operation {
    lro::Operation {
        name,
        metadata: Some(metadata),
        done: true,
        result: Some(lro::operation::Result::Error(
            spanbolt_proto::google::rpc::Status {
                code: status.code() as i32,
                message: status.message().to_string(),
                details: Vec::new(),
            },
        )),
    }
}

/// A filter on operations, as ListDatabaseOperations takes it: a subset of the AIP-160 syntax
/// production accepts. Conjunctions (`AND`) of disjunctions (`OR`) of terms, in parentheses or not; a
/// term is `name`, `done`, `error` or `metadata.@type` with `:` (has: a substring, or for `error`
/// `*` for present) or `=` (equals). Anything else is INVALID_ARGUMENT, rather than a silently
/// unfiltered list. Empty matches every operation.
pub fn operation_filter(filter: &str) -> Result<impl Fn(&lro::Operation) -> bool, Status> {
    #[derive(Debug)]
    enum Key {
        Name,
        Done,
        Error,
        Type,
    }
    struct Term {
        key: Key,
        has: bool,
        value: String,
    }
    let invalid = || Status::invalid_argument(format!("Invalid filter: {filter}"));
    let term = |t: &str| -> Result<Term, Status> {
        let t = t.trim();
        let at = t.find([':', '=']).ok_or_else(invalid)?;
        let key = match t[..at].trim() {
            "name" => Key::Name,
            "done" => Key::Done,
            "error" => Key::Error,
            "metadata.@type" => Key::Type,
            _ => return Err(invalid()),
        };
        let value = t[at + 1..].trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        if value.is_empty() {
            return Err(invalid());
        }
        Ok(Term {
            key,
            has: t.as_bytes()[at] == b':',
            value: value.to_string(),
        })
    };
    let mut all: Vec<Vec<Term>> = Vec::new();
    if !filter.trim().is_empty() {
        for conj in filter.split(" AND ") {
            let any = conj.split(" OR ").map(|t| {
                let t = t.trim().trim_start_matches('(').trim_end_matches(')');
                if t.contains(['(', ')']) {
                    return Err(invalid());
                }
                term(t)
            });
            all.push(any.collect::<Result<_, _>>()?);
        }
    }
    let matches = |t: &Term, op: &lro::Operation| -> bool {
        let text = |s: &str| {
            if t.has {
                s.contains(&t.value)
            } else {
                s == t.value
            }
        };
        match t.key {
            Key::Name => text(&op.name),
            Key::Type => text(op.metadata.as_ref().map_or("", |m| m.type_url.as_str())),
            Key::Done => op.done.to_string() == t.value,
            Key::Error => {
                let failed = matches!(op.result, Some(lro::operation::Result::Error(_)));
                if t.has && t.value == "*" {
                    failed
                } else {
                    failed.to_string() == t.value
                }
            }
        }
    };
    Ok(move |op: &lro::Operation| all.iter().all(|any| any.iter().any(|t| matches(t, op))))
}

pub struct OperationsService {
    pub emu: Arc<Emulator>,
}

#[tonic::async_trait]
impl Operations for OperationsService {
    async fn list_operations(
        &self,
        req: Request<lro::ListOperationsRequest>,
    ) -> Result<Response<lro::ListOperationsResponse>, Status> {
        let req = req.get_ref();
        let prefix = req.name.trim_end_matches('/');
        self.emu.check_operation_database(prefix)?;
        let (operations, next_page_token) = page(
            self.emu.operations_under(prefix),
            |o| &o.name,
            req.page_size,
            &req.page_token,
        );
        Ok(Response::new(lro::ListOperationsResponse {
            operations,
            next_page_token,
            unreachable: Vec::new(),
        }))
    }

    async fn get_operation(
        &self,
        req: Request<lro::GetOperationRequest>,
    ) -> Result<Response<lro::Operation>, Status> {
        Ok(Response::new(self.emu.operation(&req.get_ref().name)?))
    }

    async fn delete_operation(
        &self,
        req: Request<lro::DeleteOperationRequest>,
    ) -> Result<Response<()>, Status> {
        self.emu.delete_operation(&req.get_ref().name)?;
        Ok(Response::new(()))
    }

    async fn cancel_operation(
        &self,
        req: Request<lro::CancelOperationRequest>,
    ) -> Result<Response<()>, Status> {
        self.emu.operation(&req.get_ref().name)?;
        Ok(Response::new(()))
    }

    async fn wait_operation(
        &self,
        req: Request<lro::WaitOperationRequest>,
    ) -> Result<Response<lro::Operation>, Status> {
        Ok(Response::new(self.emu.operation(&req.get_ref().name)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(name: &str, type_url: &str, ok: bool) -> lro::Operation {
        let meta = any(type_url, &());
        if ok {
            done(name.into(), meta, any("r", &()))
        } else {
            failed(name.into(), meta, &Status::aborted("x"))
        }
    }

    #[test]
    fn filters() {
        let ddl = "type.googleapis.com/google.spanner.admin.database.v1.UpdateDatabaseDdlMetadata";
        let create = "type.googleapis.com/google.spanner.admin.database.v1.CreateDatabaseMetadata";
        let ops = [
            op("i/databases/a/operations/1", ddl, true),
            op("i/databases/b/operations/2", create, true),
            op("i/databases/b/operations/3", ddl, false),
        ];
        let names = |f: &str| -> Vec<&str> {
            let keep = operation_filter(f).unwrap();
            ops.iter()
                .filter(|o| keep(o))
                .map(|o| o.name.rsplit('/').next().unwrap())
                .collect()
        };
        assert_eq!(names(""), ["1", "2", "3"]);
        assert_eq!(names(&format!("metadata.@type:{ddl}")), ["1", "3"]);
        assert_eq!(
            names(&format!(
                "(metadata.@type={create}) OR (metadata.@type={ddl})"
            )),
            ["1", "2", "3"]
        );
        assert_eq!(
            names(&format!(
                "(metadata.@type:{ddl}) AND (name:\"databases/b/\")"
            )),
            ["3"]
        );
        assert_eq!(names("error:*"), ["3"]);
        assert_eq!(names("done:true AND error=false"), ["1", "2"]);
        assert!(operation_filter("metadata.progress.progress_percent>50").is_err());
        assert!(operation_filter("name:").is_err());
    }
}
