use super::Provider;
use vox_connections::ConnectorFunction;

impl Provider {
    pub fn functions(self) -> Vec<ConnectorFunction> {
        self.spec()
            .functions
            .iter()
            .map(|entry| entry.descriptor)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use vox_connections::{FunctionOperation, ModelAccess};

    use super::*;

    #[test]
    fn every_connector_declares_unique_named_functions_and_matching_exports() {
        let mut ids = HashSet::new();
        let mut icons = HashSet::new();
        for provider in Provider::ALL {
            let spec = provider.module_spec();
            let functions = provider.functions();
            assert_eq!(
                functions.len(),
                3 + if provider == Provider::Spotify {
                    0
                } else {
                    spec.exports.len()
                        + usize::from(matches!(provider, Provider::PlayStation | Provider::DevRev))
                }
            );
            for function in functions {
                assert!(ids.insert(function.id) && function.id.len() <= 64);
                assert!(icons.insert(function.icon));
                assert_ne!(function.label, "Activity");
                if let Some(resource) = function.resource {
                    assert!(spec.resources.iter().any(|owned| owned.name == resource));
                }
                assert!(
                    function.input_schema.ends_with(".v1")
                        && function.output_schema.ends_with(".v1")
                );
                if let Some(id) = function.export_id {
                    assert!(
                        spec.exports.iter().any(
                            |export| export.id == id && export.schema == function.output_schema
                        )
                    );
                }
                if function.model_access == ModelAccess::SelectedAccount {
                    assert_eq!(provider, Provider::Github);
                    assert_eq!(function.operation, FunctionOperation::Project);
                }
                if function.model_access == ModelAccess::LinkedStatus {
                    assert_eq!(function.operation, FunctionOperation::Status);
                }
                if function.model_access == ModelAccess::DisplaySelectedAccount {
                    assert_eq!(provider, Provider::Spotify);
                    assert_eq!(function.operation, FunctionOperation::Read);
                }
            }
        }
        assert_eq!(ids.len(), 34);
    }
}
