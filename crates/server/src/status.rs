use prost::Message;
use spanbolt_storage::{Code, Error};
use tonic::Status;

pub fn to_status(e: Error) -> Status {
    let code = match e.code {
        Code::InvalidArgument => tonic::Code::InvalidArgument,
        Code::NotFound => tonic::Code::NotFound,
        Code::AlreadyExists => tonic::Code::AlreadyExists,
        Code::FailedPrecondition => tonic::Code::FailedPrecondition,
        Code::OutOfRange => tonic::Code::OutOfRange,
        Code::Aborted => tonic::Code::Aborted,
        Code::Unimplemented => tonic::Code::Unimplemented,
        Code::Internal => tonic::Code::Internal,
        Code::DeadlineExceeded => tonic::Code::DeadlineExceeded,
        Code::ResourceExhausted => tonic::Code::ResourceExhausted,
        Code::Unavailable => tonic::Code::Unavailable,
        Code::PermissionDenied => tonic::Code::PermissionDenied,
    };
    if e.constraint {
        let detail = prost_types::Any {
            type_url: "google.spanner.ConstraintError".into(),
            value: Vec::new(),
        };
        return with_details(code, e.message, vec![detail]);
    }
    Status::new(code, e.message)
}

fn with_details(code: tonic::Code, message: String, details: Vec<prost_types::Any>) -> Status {
    let st = spanbolt_proto::google::rpc::Status {
        code: code as i32,
        message: message.clone(),
        details,
    };
    Status::with_details(code, message, st.encode_to_vec().into())
}

/// NOT_FOUND with the `ResourceInfo` detail the emulator attaches, also as its own trailer.
pub fn resource_not_found(kind: &str, type_name: &str, name: &str) -> Status {
    let info = spanbolt_proto::google::rpc::ResourceInfo {
        resource_type: format!("type.googleapis.com/{type_name}"),
        resource_name: name.to_string(),
        owner: String::new(),
        description: format!("{kind} does not exist."),
    };
    with_resource_info(format!("{kind} not found: {name}"), info)
}

/// Cloud Spanner's `ResourceInfo` for a read or mutation naming a table, column or index the
/// schema lacks (the emulator sends none): `s` with it attached when it is such a NOT_FOUND.
pub fn schema_object_not_found(s: Status) -> Status {
    if s.code() != tonic::Code::NotFound || !s.details().is_empty() {
        return s;
    }
    let m = s.message();
    let (kind, name, description) = if let Some(t) = m.strip_prefix("Table not found: ") {
        ("Table", t, "Table not found".to_string())
    } else if let Some((_, c)) = m
        .strip_prefix("Column not found in table ")
        .and_then(|r| r.split_once(": "))
    {
        ("Column", c, String::new())
    } else if let Some((t, i)) = m
        .strip_prefix("Index not found on table ")
        .and_then(|r| r.split_once(": "))
    {
        ("Index", i, format!("Index not found on table {t}"))
    } else {
        return s;
    };
    let info = spanbolt_proto::google::rpc::ResourceInfo {
        resource_type: format!("spanner.googleapis.com/{kind}"),
        resource_name: name.to_string(),
        owner: String::new(),
        description,
    };
    with_resource_info(m.to_string(), info)
}

/// NOT_FOUND carrying `info` both in its details and as the `google.rpc.resourceinfo-bin`
/// trailer.
fn with_resource_info(message: String, info: spanbolt_proto::google::rpc::ResourceInfo) -> Status {
    let detail = prost_types::Any {
        type_url: "type.googleapis.com/google.rpc.ResourceInfo".into(),
        value: info.encode_to_vec(),
    };
    let st = spanbolt_proto::google::rpc::Status {
        code: tonic::Code::NotFound as i32,
        message: message.clone(),
        details: vec![detail],
    };
    // The Java client reads the `ResourceInfo` from this trailer to raise
    // `DatabaseNotFoundException`, `SessionNotFoundException` and the like.
    let mut metadata = tonic::metadata::MetadataMap::new();
    metadata.insert_bin(
        RESOURCE_INFO_TRAILER,
        tonic::metadata::MetadataValue::from_bytes(&info.encode_to_vec()),
    );
    Status::with_details_and_metadata(
        tonic::Code::NotFound,
        message,
        st.encode_to_vec().into(),
        metadata,
    )
}

/// The trailer Cloud Spanner and the emulator carry a NOT_FOUND's `ResourceInfo` in, besides
/// `grpc-status-details-bin`.
pub const RESOURCE_INFO_TRAILER: &str = "google.rpc.resourceinfo-bin";

pub fn unimplemented(what: &str) -> Status {
    Status::unimplemented(format!("{what} is not supported by spanbolt yet."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trailer(s: &Status) -> Option<spanbolt_proto::google::rpc::ResourceInfo> {
        let v = s.metadata().get_bin(RESOURCE_INFO_TRAILER)?;
        spanbolt_proto::google::rpc::ResourceInfo::decode(&*v.to_bytes().ok()?).ok()
    }

    #[test]
    fn resource_not_found_sends_the_trailer() {
        let s = resource_not_found("Database", "google.spanner.admin.database.v1.Database", "x");
        let info = trailer(&s).expect("trailer");
        assert_eq!(info.resource_name, "x");
        assert_eq!(info.description, "Database does not exist.");
        assert!(!s.details().is_empty());
    }

    #[test]
    fn schema_objects() {
        let cases = [
            (
                "Table not found: T",
                "spanner.googleapis.com/Table",
                "T",
                "Table not found",
            ),
            (
                "Column not found in table T: C",
                "spanner.googleapis.com/Column",
                "C",
                "",
            ),
            (
                "Index not found on table T: I",
                "spanner.googleapis.com/Index",
                "I",
                "Index not found on table T",
            ),
        ];
        for (message, ty, name, description) in cases {
            let s = schema_object_not_found(Status::not_found(message));
            let info = trailer(&s).expect("trailer");
            assert_eq!(
                (info.resource_type.as_str(), info.resource_name.as_str()),
                (ty, name)
            );
            assert_eq!(info.description, description);
            assert_eq!(s.message(), message);
        }
        let other = schema_object_not_found(Status::not_found("Transaction not found"));
        assert!(trailer(&other).is_none());
        let invalid = schema_object_not_found(Status::invalid_argument("Table not found: T"));
        assert!(trailer(&invalid).is_none());
    }
}
