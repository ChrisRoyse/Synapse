use super::{
    SETUP_SOT, STORAGE_SOT,
    types::{SetupOperation, SetupResponse, StorageOperation, StorageResponse},
};
pub(super) fn storage_response(
    operation: StorageOperation,
    readback: String,
    fill: impl FnOnce(&mut StorageResponse),
) -> StorageResponse {
    let mut response = StorageResponse {
        operation,
        source_of_truth: STORAGE_SOT.to_owned(),
        readback_source_of_truth: readback,
        inspect: None,
        summary: None,
        gc_once: None,
    };
    fill(&mut response);
    response
}

pub(super) fn setup_response(
    operation: SetupOperation,
    readback: String,
    fill: impl FnOnce(&mut SetupResponse),
) -> SetupResponse {
    let mut response = SetupResponse {
        operation,
        source_of_truth: SETUP_SOT.to_owned(),
        readback_source_of_truth: readback,
        status: None,
        doctor: None,
    };
    fill(&mut response);
    response
}
