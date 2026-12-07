CREATE TABLE vox_connectors.module_contracts (
    tenant_id uuid NOT NULL,
    module text NOT NULL,
    contract jsonb NOT NULL CHECK (jsonb_typeof(contract) = 'object'),
    PRIMARY KEY (tenant_id, module)
);

ALTER TABLE vox_connectors.module_contracts ENABLE ROW LEVEL SECURITY;
