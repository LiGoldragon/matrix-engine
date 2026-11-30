use signal_matrix::MatrixOperation;

#[test]
fn signal_matrix_operation_set_is_closed_at_six_operations_without_atomic() {
    let operations = [
        MatrixOperation::Assert,
        MatrixOperation::Mutate,
        MatrixOperation::Retract,
        MatrixOperation::Match,
        MatrixOperation::Subscribe,
        MatrixOperation::Validate,
    ];

    assert_eq!(operations.len(), 6);
    for operation in operations {
        assert!(MatrixOperationWitness::accepts(operation));
    }
}

struct MatrixOperationWitness;

impl MatrixOperationWitness {
    fn accepts(operation: MatrixOperation) -> bool {
        match operation {
            MatrixOperation::Assert
            | MatrixOperation::Mutate
            | MatrixOperation::Retract
            | MatrixOperation::Match
            | MatrixOperation::Subscribe
            | MatrixOperation::Validate => true,
        }
    }
}
