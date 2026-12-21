# Honey IPC 接口契约

后端接口的权威来源是 `src-tauri/src/honey/mod.rs` 的 `#[tauri::command]` 签名。
本文件由 `node scripts/honey-ipc.mjs doc` 生成，请勿手改；
`node --test scripts/honey-ipc-alignment.test.mjs` 会校验本文与源码一致。

## 五方对齐

| 面 | 位置 | 数量 |
| --- | --- | --- |
| Rust 命令定义 | `src-tauri/src/honey/mod.rs` | 79 |
| invoke_handler 注册 | `src-tauri/src/lib.rs` | 79 |
| 权限 commands.allow | `src-tauri/permissions/desktop-shell.toml` | 79 |
| capability 授权 | `src-tauri/capabilities/desktop-dialog.json` | 79 |
| TS 绑定 | `lib/honey-bindings.ts`（tauri-specta 生成） | 79 |

## 命名与类型约定

- Rust `honey_snake_case` → TS `honeySnakeCase`；权限标识 `allow-honey-kebab-case`。
- Tauri 把 JS 侧 camelCase 实参映射到 Rust snake_case 形参，所以 TS 载荷键是 camelCase。
- `tauri::State` / `tauri::AppHandle` 是注入参数，不出现在 TS 签名里。
- 返回一律 `HoneyResult<T>` → `Promise<Result<T, HoneyError>>`；`()` → `null`，`Option<T>` → `T | null`，`Vec<T>` → `T[]`。
- 调用方必须判 `status === "ok"`；`error` 分支是 `HoneyError`，不要吞掉。

## 命令清单

| 命令 | async | 参数（Rust → TS） | 返回 | 权限 |
| --- | --- | --- | --- | --- |
| `honey_foundation_info` | 否 | — | `HoneyResult<HoneyFoundationInfo>` → `HoneyFoundationInfo` | `allow-honey-foundation-info` |
| `honey_sidecar_health` | 是 | — | `HoneyResult<SidecarHealthReport>` → `SidecarHealthReport` | `allow-honey-sidecar-health` |
| `honey_list_adapters` | 否 | — | `HoneyResult<AdaptersPolicySummary>` → `AdaptersPolicySummary` | `allow-honey-list-adapters` |
| `honey_check_adapter_health` | 否 | `adapter_id: String` → `adapterId: string` | `HoneyResult<AdapterHealthReport>` → `AdapterHealthReport` | `allow-honey-check-adapter-health` |
| `honey_update_adapter_config` | 否 | `config: AdapterConfig` → `config: AdapterConfig` | `HoneyResult<AdaptersPolicySummary>` → `AdaptersPolicySummary` | `allow-honey-update-adapter-config` |
| `honey_enqueue_onboarding_software` | 是 | `software_ids: Vec<String>` → `softwareIds: string[]` | `HoneyResult<Vec<OnboardingQueueItem>>` → `OnboardingQueueItem[]` | `allow-honey-enqueue-onboarding-software` |
| `honey_get_onboarding_state` | 是 | — | `HoneyResult<OnboardingQueueOverview>` → `OnboardingQueueOverview` | `allow-honey-get-onboarding-state` |
| `honey_advance_or_pause_onboarding` | 是 | `task_id: String` → `taskId: string`<br>`action: QueueAction` → `action: QueueAction` | `HoneyResult<OnboardingQueueItem>` → `OnboardingQueueItem` | `allow-honey-advance-or-pause-onboarding` |
| `honey_run_builtin_interface_probes` | 是 | `software_id: String` → `softwareId: string` | `HoneyResult<Vec<InterfaceProbe>>` → `InterfaceProbe[]` | `allow-honey-run-builtin-interface-probes` |
| `honey_submit_live_probe_draft` | 是 | `input: LiveProbeDraftInput` → `input: LiveProbeDraftInput` | `HoneyResult<InterfaceProbe>` → `InterfaceProbe` | `allow-honey-submit-live-probe-draft` |
| `honey_execute_approved_live_probe` | 是 | `probe_id: String` → `probeId: string`<br>`approved_command_sha256: String` → `approvedCommandSha256: string` | `HoneyResult<InterfaceProbe>` → `InterfaceProbe` | `allow-honey-execute-approved-live-probe` |
| `honey_decide_interface_adoption` | 是 | `probe_id: String` → `probeId: string`<br>`decision: AdoptionDecision` → `decision: AdoptionDecision`<br>`note: Option<String>` → `note: string | null` | `HoneyResult<InterfaceProbe>` → `InterfaceProbe` | `allow-honey-decide-interface-adoption` |
| `honey_register_community_script` | 是 | `input: CommunityScriptInput` → `input: CommunityScriptInput` | `HoneyResult<CommunityScript>` → `CommunityScript` | `allow-honey-register-community-script` |
| `honey_decide_community_script_adoption` | 是 | `script_id: String` → `scriptId: string`<br>`decision: ScriptAdoptionDecision` → `decision: ScriptAdoptionDecision`<br>`direct_exec_confirm: bool` → `directExecConfirm: boolean` | `HoneyResult<CommunityScript>` → `CommunityScript` | `allow-honey-decide-community-script-adoption` |
| `honey_confirm_launch_instruction` | 是 | `software_id: String` → `softwareId: string`<br>`window_key: String` → `windowKey: string`<br>`instruction: String` → `instruction: string` | `HoneyResult<LaunchConfirmation>` → `LaunchConfirmation` | `allow-honey-confirm-launch-instruction` |
| `honey_preregister_window_regions` | 是 | `software_id: String` → `softwareId: string`<br>`hwnd: u64` → `hwnd: number` | `HoneyResult<WindowStructureProposal>` → `WindowStructureProposal` | `allow-honey-preregister-window-regions` |
| `honey_save_calibrated_regions` | 是 | `input: SaveCalibratedRegionsInput` → `input: SaveCalibratedRegionsInput` | `HoneyResult<WindowStructure>` → `WindowStructure` | `allow-honey-save-calibrated-regions` |
| `honey_list_window_structures` | 是 | `software_id: String` → `softwareId: string` | `HoneyResult<Vec<WindowStructureDetail>>` → `WindowStructureDetail[]` | `allow-honey-list-window-structures` |
| `honey_traverse_and_index_tree` | 是 | `input: SafeTraversalInput` → `input: SafeTraversalInput` | `HoneyResult<TraversalSummary>` → `TraversalSummary` | `allow-honey-traverse-and-index-tree` |
| `honey_solidify_capability_script` | 是 | `input: SolidifyScriptInput` → `input: SolidifyScriptInput` | `HoneyResult<CapabilityScript>` → `CapabilityScript` | `allow-honey-solidify-capability-script` |
| `honey_list_capability_scripts` | 是 | `software_id: String` → `softwareId: string` | `HoneyResult<Vec<CapabilityScript>>` → `CapabilityScript[]` | `allow-honey-list-capability-scripts` |
| `honey_dispatch_capability_script` | 是 | `software_id: String` → `softwareId: string`<br>`feature_path_or_intent: String` → `featurePathOrIntent: string`<br>`approval: Option<BoundApproval>` → `approval: BoundApproval | null` | `HoneyResult<ScriptDispatchResult>` → `ScriptDispatchResult` | `allow-honey-dispatch-capability-script` |
| `honey_get_capability_ledger` | 是 | `software_id: String` → `softwareId: string`<br>`filter: Option<LedgerFilter>` → `filter: LedgerFilter | null` | `HoneyResult<Vec<CapabilityLedgerEntry>>` → `CapabilityLedgerEntry[]` | `allow-honey-get-capability-ledger` |
| `honey_annotate_ledger_entry` | 是 | `input: AnnotateLedgerInput` → `input: AnnotateLedgerInput` | `HoneyResult<CapabilityLedgerEntry>` → `CapabilityLedgerEntry` | `allow-honey-annotate-ledger-entry` |
| `honey_export_capability_ledger` | 是 | `software_id: String` → `softwareId: string`<br>`format: LedgerExportFormat` → `format: LedgerExportFormat` | `HoneyResult<String>` → `string` | `allow-honey-export-capability-ledger` |
| `honey_clear_software_bundle` | 是 | `software_id: String` → `softwareId: string` | `HoneyResult<()>` → `null` | `allow-honey-clear-software-bundle` |
| `honey_export_software_bundle` | 是 | `software_id: String` → `softwareId: string`<br>`dest_dir: String` → `destDir: string` | `HoneyResult<String>` → `string` | `allow-honey-export-software-bundle` |
| `honey_start_cross_scan` | 是 | `opts: CrossScanOptions` → `opts: CrossScanOptions` | `HoneyResult<ScanJobId>` → `ScanJobId` | `allow-honey-start-cross-scan` |
| `honey_cancel_cross_scan` | 否 | `job_id: String` → `jobId: string` | `HoneyResult<()>` → `null` | `allow-honey-cancel-cross-scan` |
| `honey_scan_installed_software` | 是 | `authorized: bool` → `authorized: boolean` | `HoneyResult<Vec<InstalledSoftwareCandidate>>` → `InstalledSoftwareCandidate[]` | `allow-honey-scan-installed-software` |
| `honey_crawl_software_uia` | 是 | `software_id: String` → `softwareId: string`<br>`lock_id: Option<String>` → `lockId: string | null` | `HoneyResult<CrawlUiaSummary>` → `CrawlUiaSummary` | `allow-honey-crawl-software-uia` |
| `honey_register_software` | 是 | `input: RegisterSoftwareInput` → `input: RegisterSoftwareInput` | `HoneyResult<SoftwareAsset>` → `SoftwareAsset` | `allow-honey-register-software` |
| `honey_list_software` | 是 | — | `HoneyResult<Vec<SoftwareAsset>>` → `SoftwareAsset[]` | `allow-honey-list-software` |
| `honey_complete_software_init` | 否 | `software_id: String` → `softwareId: string` | `HoneyResult<SoftwareAsset>` → `SoftwareAsset` | `allow-honey-complete-software-init` |
| `honey_set_practice_dir` | 否 | `software_id: String` → `softwareId: string`<br>`dir_path: String` → `dirPath: string` | `HoneyResult<SoftwareAsset>` → `SoftwareAsset` | `allow-honey-set-practice-dir` |
| `honey_scan_local_docs` | 是 | `software_id: String` → `softwareId: string` | `HoneyResult<Vec<LocalDocEntry>>` → `LocalDocEntry[]` | `allow-honey-scan-local-docs` |
| `honey_ingest_local_docs` | 是 | `software_id: String` → `softwareId: string`<br>`file_paths: Vec<String>` → `filePaths: string[]` | `HoneyResult<IngestDocsStats>` → `IngestDocsStats` | `allow-honey-ingest-local-docs` |
| `honey_search_doc_chunks` | 是 | `software_id: String` → `softwareId: string`<br>`query: String` → `query: string`<br>`top_k: u32` → `topK: number` | `HoneyResult<Vec<DocSearchHit>>` → `DocSearchHit[]` | `allow-honey-search-doc-chunks` |
| `honey_fetch_web_doc_via_adapter` | 是 | `input: WebDocFetchInput` → `input: WebDocFetchInput` | `HoneyResult<IngestDocsStats>` → `IngestDocsStats` | `allow-honey-fetch-web-doc-via-adapter` |
| `honey_upsert_capability_tree` | 是 | `software_id: String` → `softwareId: string`<br>`nodes: Vec<CapabilityNodeInput>` → `nodes: CapabilityNodeInput[]` | `HoneyResult<UpsertTreeStats>` → `UpsertTreeStats` | `allow-honey-upsert-capability-tree` |
| `honey_query_capabilities` | 是 | `software_id: String` → `softwareId: string`<br>`query: Option<String>` → `query: string | null`<br>`parent_id: Option<String>` → `parentId: string | null`<br>`top_k: Option<u32>` → `topK: number | null` | `HoneyResult<Vec<CapabilitySearchHit>>` → `CapabilitySearchHit[]` | `allow-honey-query-capabilities` |
| `honey_get_software_coverage_stats` | 否 | `software_id: String` → `softwareId: string` | `HoneyResult<CoverageStats>` → `CoverageStats` | `allow-honey-get-software-coverage-stats` |
| `honey_list_engines` | 是 | — | `HoneyResult<Vec<EngineInfo>>` → `EngineInfo[]` | `allow-honey-list-engines` |
| `honey_check_engine_health` | 是 | `engine_id: String` → `engineId: string` | `HoneyResult<Vec<EngineInfo>>` → `EngineInfo[]` | `allow-honey-check-engine-health` |
| `honey_get_routing_settings` | 是 | — | `HoneyResult<Vec<String>>` → `string[]` | `allow-honey-get-routing-settings` |
| `honey_update_routing_settings` | 是 | `engine_id: String` → `engineId: string`<br>`enabled: bool` → `enabled: boolean` | `HoneyResult<Vec<EngineInfo>>` → `EngineInfo[]` | `allow-honey-update-routing-settings` |
| `honey_explain_route` | 是 | `operation: String` → `operation: string` | `HoneyResult<Vec<String>>` → `string[]` | `allow-honey-explain-route` |
| `honey_get_input_status` | 是 | — | `HoneyResult<String>` → `string` | `allow-honey-get-input-status` |
| `honey_emergency_stop` | 是 | — | `HoneyResult<()>` → `null` | `allow-honey-emergency-stop` |
| `honey_resume_input` | 是 | — | `HoneyResult<()>` → `null` | `allow-honey-resume-input` |
| `honey_picker_ready` | 是 | `generation: u32` → `generation: number` | `HoneyResult<()>` → `null` | `allow-honey-picker-ready` |
| `honey_open_region_picker` | 是 | — | `HoneyResult<()>` → `null` | `allow-honey-open-region-picker` |
| `honey_confirm_region_selection` | 是 | `rect: ScreenRect` → `rect: ScreenRect` | `HoneyResult<ActiveRegionLock>` → `ActiveRegionLock` | `allow-honey-confirm-region-selection` |
| `honey_confirm_logical_region_selection` | 是 | `selection: LogicalSelectionRect` → `selection: LogicalSelectionRect`<br>`target_hwnd: Option<u64>` → `targetHwnd: number | null` | `HoneyResult<ActiveRegionLock>` → `ActiveRegionLock` | `allow-honey-confirm-logical-region-selection` |
| `honey_close_region_picker` | 是 | — | `HoneyResult<()>` → `null` | `allow-honey-close-region-picker` |
| `honey_clear_region_lock` | 是 | — | `HoneyResult<()>` → `null` | `allow-honey-clear-region-lock` |
| `honey_get_active_region_lock` | 否 | — | `HoneyResult<Option<ActiveRegionLock>>` → `ActiveRegionLock | null` | `allow-honey-get-active-region-lock` |
| `honey_capture_region_snapshot` | 是 | — | `HoneyResult<ActiveRegionLock>` → `ActiveRegionLock` | `allow-honey-capture-region-snapshot` |
| `honey_inspect_region_uia` | 是 | `lock_id: String` → `lockId: string` | `HoneyResult<Vec<UiaElementSummary>>` → `UiaElementSummary[]` | `allow-honey-inspect-region-uia` |
| `honey_issue_impulse_consent_token` | 是 | `task_summary: String` → `taskSummary: string`<br>`target_hwnd: Option<u64>` → `targetHwnd: number | null` | `HoneyResult<ImpulseConsentGrant>` → `ImpulseConsentGrant` | `allow-honey-issue-impulse-consent-token` |
| `honey_execute_guarded_action` | 是 | `request: GuardedActionRequest` → `request: GuardedActionRequest` | `HoneyResult<GuardedActionReceipt>` → `GuardedActionReceipt` | `allow-honey-execute-guarded-action` |
| `honey_read_capture_preview` | 是 | `file_path: String` → `filePath: string` | `HoneyResult<String>` → `string` | `allow-honey-read-capture-preview` |
| `honey_invoke_ecosystem_bridge` | 是 | `request: EcosystemBridgeRequest` → `request: EcosystemBridgeRequest` | `HoneyResult<EcosystemBridgeReceipt>` → `EcosystemBridgeReceipt` | `allow-honey-invoke-ecosystem-bridge` |
| `honey_create_workflow_draft` | 是 | `input: CreateWorkflowInput` → `input: CreateWorkflowInput` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-create-workflow-draft` |
| `honey_update_workflow_step` | 是 | `step_id: String` → `stepId: string`<br>`patch: WorkflowStepPatch` → `patch: WorkflowStepPatch` | `HoneyResult<WorkflowStep>` → `WorkflowStep` | `allow-honey-update-workflow-step` |
| `honey_add_workflow_step` | 是 | `workflow_id: String` → `workflowId: string`<br>`step: WorkflowStepInput` → `step: WorkflowStepInput` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-add-workflow-step` |
| `honey_delete_workflow_step` | 是 | `step_id: String` → `stepId: string` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-delete-workflow-step` |
| `honey_reorder_workflow_steps` | 是 | `workflow_id: String` → `workflowId: string`<br>`ordered_step_ids: Vec<String>` → `orderedStepIds: string[]` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-reorder-workflow-steps` |
| `honey_solidify_workflow` | 是 | `workflow_id: String` → `workflowId: string` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-solidify-workflow` |
| `honey_list_workflows` | 是 | `software_id: Option<String>` → `softwareId: string | null`<br>`status: Option<String>` → `status: string | null` | `HoneyResult<Vec<WorkflowSummary>>` → `WorkflowSummary[]` | `allow-honey-list-workflows` |
| `honey_get_workflow_detail` | 是 | `workflow_id: String` → `workflowId: string` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-get-workflow-detail` |
| `honey_rebind_workflow_region` | 是 | `workflow_id: String` → `workflowId: string`<br>`lock_id: String` → `lockId: string` | `HoneyResult<WorkflowSnapshot>` → `WorkflowSnapshot` | `allow-honey-rebind-workflow-region` |
| `honey_replay_workflow` | 是 | `workflow_id: String` → `workflowId: string`<br>`opts: ReplayOptions` → `opts: ReplayOptions` | `HoneyResult<ReplayRunId>` → `ReplayRunId` | `allow-honey-replay-workflow` |
| `honey_resume_replay` | 是 | `run_id: String` → `runId: string`<br>`decision: ReplayResumeDecision` → `decision: ReplayResumeDecision` | `HoneyResult<ReplayRunId>` → `ReplayRunId` | `allow-honey-resume-replay` |
| `honey_list_audit_events` | 是 | `limit: Option<u32>` → `limit: number | null` | `HoneyResult<Vec<AuditEventRecord>>` → `AuditEventRecord[]` | `allow-honey-list-audit-events` |
| `honey_reset_circuit` | 否 | `target_hwnd: u64` → `targetHwnd: number` | `HoneyResult<()>` → `null` | `allow-honey-reset-circuit` |
| `honey_replay_status` | 否 | `run_id: String` → `runId: string` | `HoneyResult<String>` → `string` | `allow-honey-replay-status` |
| `honey_get_replay_run` | 否 | `run_id: String` → `runId: string` | `HoneyResult<ReplayRunDetail>` → `ReplayRunDetail` | `allow-honey-get-replay-run` |
| `honey_cancel_replay` | 否 | `run_id: String` → `runId: string` | `HoneyResult<()>` → `null` | `allow-honey-cancel-replay` |

## 前端消费

前端调用点覆盖 79 / 79 个命令。

| 命令 | 调用位置 |
| --- | --- |
| `honeyFoundationInfo` | `components/honey/HoneySettingsPanel.tsx` |
| `honeySidecarHealth` | `components/honey/HoneySettingsPanel.tsx` |
| `honeyListAdapters` | `components/honey/HoneySettingsPanel.tsx` |
| `honeyCheckAdapterHealth` | `components/honey/HoneySettingsPanel.tsx` |
| `honeyUpdateAdapterConfig` | `components/honey/HoneySettingsPanel.tsx` |
| `honeyEnqueueOnboardingSoftware` | `components/honey/InitWizard.tsx` |
| `honeyGetOnboardingState` | `components/honey/InitWizard.tsx` |
| `honeyAdvanceOrPauseOnboarding` | `components/honey/CapabilityLedgerPanel.tsx`<br>`components/honey/OnboardingQueuePanel.tsx`<br>`components/honey/StructureCalibrator.tsx` |
| `honeyRunBuiltinInterfaceProbes` | `components/honey/ResearchPanel.tsx` |
| `honeySubmitLiveProbeDraft` | `components/honey/ResearchPanel.tsx` |
| `honeyExecuteApprovedLiveProbe` | `components/honey/ResearchPanel.tsx` |
| `honeyDecideInterfaceAdoption` | `components/honey/ResearchPanel.tsx` |
| `honeyRegisterCommunityScript` | `components/honey/ResearchPanel.tsx` |
| `honeyDecideCommunityScriptAdoption` | `components/honey/ResearchPanel.tsx` |
| `honeyConfirmLaunchInstruction` | `components/honey/StructureCalibrator.tsx` |
| `honeyPreregisterWindowRegions` | `components/honey/StructureCalibrator.tsx` |
| `honeySaveCalibratedRegions` | `components/honey/StructureCalibrator.tsx` |
| `honeyListWindowStructures` | `components/honey/CapabilityLedgerPanel.tsx`<br>`components/honey/StructureCalibrator.tsx` |
| `honeyTraverseAndIndexTree` | `components/honey/CapabilityLedgerPanel.tsx` |
| `honeySolidifyCapabilityScript` | `components/honey/CapabilityLedgerPanel.tsx` |
| `honeyListCapabilityScripts` | `components/honey/CapabilityLedgerPanel.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyDispatchCapabilityScript` | `components/honey/CapabilityLedgerPanel.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyGetCapabilityLedger` | `components/honey/CapabilityLedgerPanel.tsx` |
| `honeyAnnotateLedgerEntry` | `components/honey/CapabilityLedgerPanel.tsx` |
| `honeyExportCapabilityLedger` | `components/honey/CapabilityLedgerPanel.tsx` |
| `honeyClearSoftwareBundle` | `components/honey/OnboardingQueuePanel.tsx` |
| `honeyExportSoftwareBundle` | `components/honey/OnboardingQueuePanel.tsx` |
| `honeyStartCrossScan` | `components/honey/InitWizard.tsx` |
| `honeyCancelCrossScan` | `components/honey/InitWizard.tsx` |
| `honeyScanInstalledSoftware` | `components/honey/InitWizard.tsx` |
| `honeyCrawlSoftwareUia` | `components/honey/DeepPlanPanel.tsx`<br>`components/honey/InitWizard.tsx` |
| `honeyRegisterSoftware` | `components/honey/InitWizard.tsx` |
| `honeyListSoftware` | `components/honey/HoneyWorkspace.tsx` |
| `honeyCompleteSoftwareInit` | `components/honey/InitWizard.tsx` |
| `honeySetPracticeDir` | `components/honey/InitWizard.tsx` |
| `honeyScanLocalDocs` | `components/honey/InitWizard.tsx` |
| `honeyIngestLocalDocs` | `components/honey/InitWizard.tsx` |
| `honeySearchDocChunks` | `components/honey/CapabilityLedgerPanel.tsx`<br>`components/honey/DeepPlanPanel.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyFetchWebDocViaAdapter` | `components/honey/InitWizard.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyUpsertCapabilityTree` | `components/honey/InitWizard.tsx` |
| `honeyQueryCapabilities` | `components/honey/DeepPlanPanel.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyGetSoftwareCoverageStats` | `components/honey/InitWizard.tsx` |
| `honeyListEngines` | `components/honey/EnginePanel.tsx` |
| `honeyCheckEngineHealth` | `components/honey/EnginePanel.tsx` |
| `honeyGetRoutingSettings` | `components/honey/EnginePanel.tsx` |
| `honeyUpdateRoutingSettings` | `components/honey/EnginePanel.tsx` |
| `honeyExplainRoute` | `components/honey/EnginePanel.tsx` |
| `honeyGetInputStatus` | `components/honey/EnginePanel.tsx` |
| `honeyEmergencyStop` | `components/honey/EnginePanel.tsx` |
| `honeyResumeInput` | `components/honey/EnginePanel.tsx` |
| `honeyPickerReady` | `components/honey/RegionPickerOverlay.tsx` |
| `honeyOpenRegionPicker` | `components/honey/DeepPlanPanel.tsx`<br>`components/honey/HoneyWorkspace.tsx`<br>`components/honey/InitWizard.tsx` |
| `honeyConfirmRegionSelection` | `components/honey/DeepPlanPanel.tsx` |
| `honeyConfirmLogicalRegionSelection` | `components/honey/RegionPickerOverlay.tsx` |
| `honeyCloseRegionPicker` | `components/honey/RegionPickerOverlay.tsx` |
| `honeyClearRegionLock` | `components/honey/DeepPlanPanel.tsx`<br>`components/honey/HoneyWorkspace.tsx` |
| `honeyGetActiveRegionLock` | `components/honey/HoneyWorkspace.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyCaptureRegionSnapshot` | `components/honey/DeepPlanPanel.tsx`<br>`components/honey/HoneyWorkspace.tsx` |
| `honeyInspectRegionUia` | `components/honey/DeepPlanPanel.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyIssueImpulseConsentToken` | `components/honey/HoneyWorkspace.tsx` |
| `honeyExecuteGuardedAction` | `components/honey/DeepPlanPanel.tsx`<br>`lib/honey-agent-bridge.ts` |
| `honeyReadCapturePreview` | `components/honey/CapturePreviewImage.tsx`<br>`components/honey/RegionSnapshotStage.tsx` |
| `honeyInvokeEcosystemBridge` | `components/honey/DeepPlanPanel.tsx` |
| `honeyCreateWorkflowDraft` | `components/honey/DeepPlanPanel.tsx` |
| `honeyUpdateWorkflowStep` | `components/honey/ReplayPanel.tsx` |
| `honeyAddWorkflowStep` | `components/honey/DeepPlanPanel.tsx`<br>`components/honey/ReplayPanel.tsx` |
| `honeyDeleteWorkflowStep` | `components/honey/ReplayPanel.tsx` |
| `honeyReorderWorkflowSteps` | `components/honey/ReplayPanel.tsx` |
| `honeySolidifyWorkflow` | `components/honey/DeepPlanPanel.tsx` |
| `honeyListWorkflows` | `components/honey/CapabilityLedgerPanel.tsx`<br>`components/honey/HoneyWorkspace.tsx` |
| `honeyGetWorkflowDetail` | `components/honey/HoneyWorkspace.tsx` |
| `honeyRebindWorkflowRegion` | `components/honey/ReplayPanel.tsx` |
| `honeyReplayWorkflow` | `components/honey/ReplayPanel.tsx` |
| `honeyResumeReplay` | `components/honey/ReplayPanel.tsx` |
| `honeyListAuditEvents` | `components/honey/HoneySettingsPanel.tsx` |
| `honeyResetCircuit` | `components/honey/ReplayPanel.tsx` |
| `honeyReplayStatus` | `components/honey/HoneyWorkspace.tsx` |
| `honeyGetReplayRun` | `components/honey/HoneyWorkspace.tsx` |
| `honeyCancelReplay` | `components/honey/ReplayPanel.tsx` |

## 命令说明

### `honey_foundation_info`

Returns Honey foundation metadata and current injected clock timestamp.

- TS：`commands.honeyFoundationInfo()`
- 注册：已注册；capability：已授权

### `honey_sidecar_health`

Resolves `cua-driver` without searching `PATH` and probes version + `CONTRACT_VERSION`.

- TS：`commands.honeySidecarHealth()`
- 注册：已注册；capability：已授权

### `honey_list_adapters`

Lists Tier-1 locked domains and Tier-2 adapter configs loaded from `adapters.toml`.

- TS：`commands.honeyListAdapters()`
- 注册：已注册；capability：已授权

### `honey_check_adapter_health`

Probes availability of an individual configured Tier-2 adapter executable.

- TS：`commands.honeyCheckAdapterHealth(adapterId: string)`
- 注册：已注册；capability：已授权

### `honey_update_adapter_config`

Validates Harness policy invariants and updates an adapter entry in `adapters.toml`.

- TS：`commands.honeyUpdateAdapterConfig(config: AdapterConfig)`
- 注册：已注册；capability：已授权

### `honey_enqueue_onboarding_software`

Confirm the selected software IDs as one atomic Gate 1 batch.

- TS：`commands.honeyEnqueueOnboardingSoftware(softwareIds: string[])`
- 注册：已注册；capability：已授权

### `honey_get_onboarding_state`

Read the durable queue in FIFO order without claiming any work.

- TS：`commands.honeyGetOnboardingState()`
- 注册：已注册；capability：已授权

### `honey_advance_or_pause_onboarding`

Apply a lifecycle action to this task generation, never a stage transition.

- TS：`commands.honeyAdvanceOrPauseOnboarding(taskId: string, action: QueueAction)`
- 注册：已注册；capability：已授权

### `honey_run_builtin_interface_probes`

Discover static interfaces without executing the target.

- TS：`commands.honeyRunBuiltinInterfaceProbes(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_submit_live_probe_draft`

Prepare a task-bound read-only probe for human review.

- TS：`commands.honeySubmitLiveProbeDraft(input: LiveProbeDraftInput)`
- 注册：已注册；capability：已授权

### `honey_execute_approved_live_probe`

Approve and run one unchanged read-only query.

- TS：`commands.honeyExecuteApprovedLiveProbe(probeId: string, approvedCommandSha256: string)`
- 注册：已注册；capability：已授权

### `honey_decide_interface_adoption`

Record the operator's adoption decision for a probe.

- TS：`commands.honeyDecideInterfaceAdoption(probeId: string, decision: AdoptionDecision, note: string | null)`
- 注册：已注册；capability：已授权

### `honey_register_community_script`

Snapshot and statically audit community source.

- TS：`commands.honeyRegisterCommunityScript(input: CommunityScriptInput)`
- 注册：已注册；capability：已授权

### `honey_decide_community_script_adoption`

Record script adoption and optional separate hash pin authorization.

- TS：`commands.honeyDecideCommunityScriptAdoption(scriptId: string, decision: ScriptAdoptionDecision, directExecConfirm: boolean)`
- 注册：已注册；capability：已授权

### `honey_confirm_launch_instruction`

Confirm manual launch instructions independently of probe approval.

- TS：`commands.honeyConfirmLaunchInstruction(softwareId: string, windowKey: string, instruction: string)`
- 注册：已注册；capability：已授权

### `honey_preregister_window_regions`

Capture a temporary proposal for a confirmed window.

- TS：`commands.honeyPreregisterWindowRegions(softwareId: string, hwnd: number)`
- 注册：已注册；capability：已授权

### `honey_save_calibrated_regions`

Commit reviewed regions and their baseline and crop checksums.

- TS：`commands.honeySaveCalibratedRegions(input: SaveCalibratedRegionsInput)`
- 注册：已注册；capability：已授权

### `honey_list_window_structures`

Read calibrated windows belonging to one software account.

- TS：`commands.honeyListWindowStructures(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_traverse_and_index_tree`

（源码无文档注释）

- TS：`commands.honeyTraverseAndIndexTree(input: SafeTraversalInput)`
- 注册：已注册；capability：已授权

### `honey_solidify_capability_script`

（源码无文档注释）

- TS：`commands.honeySolidifyCapabilityScript(input: SolidifyScriptInput)`
- 注册：已注册；capability：已授权

### `honey_list_capability_scripts`

（源码无文档注释）

- TS：`commands.honeyListCapabilityScripts(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_dispatch_capability_script`

（源码无文档注释）

- TS：`commands.honeyDispatchCapabilityScript(softwareId: string, featurePathOrIntent: string, approval: BoundApproval | null)`
- 注册：已注册；capability：已授权

### `honey_get_capability_ledger`

（源码无文档注释）

- TS：`commands.honeyGetCapabilityLedger(softwareId: string, filter: LedgerFilter | null)`
- 注册：已注册；capability：已授权

### `honey_annotate_ledger_entry`

（源码无文档注释）

- TS：`commands.honeyAnnotateLedgerEntry(input: AnnotateLedgerInput)`
- 注册：已注册；capability：已授权

### `honey_export_capability_ledger`

（源码无文档注释）

- TS：`commands.honeyExportCapabilityLedger(softwareId: string, format: LedgerExportFormat)`
- 注册：已注册；capability：已授权

### `honey_clear_software_bundle`

Clear one confirmed inactive software account and its private files.

- TS：`commands.honeyClearSoftwareBundle(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_export_software_bundle`

Export a single software account into a new directory outside Honey.

- TS：`commands.honeyExportSoftwareBundle(softwareId: string, destDir: string)`
- 注册：已注册；capability：已授权

### `honey_start_cross_scan`

Start authorized discovery and report batches on honey://cross-scan-progress.

- TS：`commands.honeyStartCrossScan(opts: CrossScanOptions)`
- 注册：已注册；capability：已授权

### `honey_cancel_cross_scan`

Cooperatively stop only the specified discovery job.

- TS：`commands.honeyCancelCrossScan(jobId: string)`
- 注册：已注册；capability：已授权

### `honey_scan_installed_software`

Scans installed Windows desktop software only when explicit user consent is granted.

- TS：`commands.honeyScanInstalledSoftware(authorized: boolean)`
- 注册：已注册；capability：已授权

### `honey_crawl_software_uia`

Crawls live UIA controls inside the active region lock's target window and upserts discovered nodes.

- TS：`commands.honeyCrawlSoftwareUia(softwareId: string, lockId: string | null)`
- 注册：已注册；capability：已授权

### `honey_register_software`

Registers or updates a target software version in `software_assets`.

- TS：`commands.honeyRegisterSoftware(input: RegisterSoftwareInput)`
- 注册：已注册；capability：已授权

### `honey_list_software`

Lists all registered target software assets and their onboarding readiness status.

- TS：`commands.honeyListSoftware()`
- 注册：已注册；capability：已授权

### `honey_complete_software_init`

Marks a target software asset `ready` after `practiceDir` (`可实操目录`) has been locked.

- TS：`commands.honeyCompleteSoftwareInit(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_set_practice_dir`

Validates and stores the user-authorized `practiceDir` (`可实操目录`) for a software asset.

- TS：`commands.honeySetPracticeDir(softwareId: string, dirPath: string)`
- 注册：已注册；capability：已授权

### `honey_scan_local_docs`

Discovers documentation files prioritizing the software's `install_dir` ahead of fallback folders.

- TS：`commands.honeyScanLocalDocs(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_ingest_local_docs`

Parses, embeds, and indexes local documentation files for a registered software asset.

- TS：`commands.honeyIngestLocalDocs(softwareId: string, filePaths: string[])`
- 注册：已注册；capability：已授权

### `honey_search_doc_chunks`

Queries a software version's indexed docs via FTS5 BM25 + `sqlite-vec` KNN + RRF (`k = 60`).

- TS：`commands.honeySearchDocChunks(softwareId: string, query: string, topK: number)`
- 注册：已注册；capability：已授权

### `honey_fetch_web_doc_via_adapter`

Fetches web documentation via a policy-guarded Tier-2 adapter and indexes extracted chunks.

- TS：`commands.honeyFetchWebDocViaAdapter(input: WebDocFetchInput)`
- 注册：已注册；capability：已授权

### `honey_upsert_capability_tree`

Upserts a hierarchical capability tree and keeps FTS5 + `sqlite-vec` indices synchronized.

- TS：`commands.honeyUpsertCapabilityTree(softwareId: string, nodes: CapabilityNodeInput[])`
- 注册：已注册；capability：已授权

### `honey_query_capabilities`

Queries software capability nodes by parent filter and/or hybrid RRF search.

- TS：`commands.honeyQueryCapabilities(softwareId: string, query: string | null, parentId: string | null, topK: number | null)`
- 注册：已注册；capability：已授权

### `honey_get_software_coverage_stats`

Returns hierarchy coverage and documentation completion statistics for a software version.

- TS：`commands.honeyGetSoftwareCoverageStats(softwareId: string)`
- 注册：已注册；capability：已授权

### `honey_list_engines`

（源码无文档注释）

- TS：`commands.honeyListEngines()`
- 注册：已注册；capability：已授权

### `honey_check_engine_health`

（源码无文档注释）

- TS：`commands.honeyCheckEngineHealth(engineId: string)`
- 注册：已注册；capability：已授权

### `honey_get_routing_settings`

（源码无文档注释）

- TS：`commands.honeyGetRoutingSettings()`
- 注册：已注册；capability：已授权

### `honey_update_routing_settings`

（源码无文档注释）

- TS：`commands.honeyUpdateRoutingSettings(engineId: string, enabled: boolean)`
- 注册：已注册；capability：已授权

### `honey_explain_route`

（源码无文档注释）

- TS：`commands.honeyExplainRoute(operation: string)`
- 注册：已注册；capability：已授权

### `honey_get_input_status`

（源码无文档注释）

- TS：`commands.honeyGetInputStatus()`
- 注册：已注册；capability：已授权

### `honey_emergency_stop`

（源码无文档注释）

- TS：`commands.honeyEmergencyStop()`
- 注册：已注册；capability：已授权

### `honey_resume_input`

（源码无文档注释）

- TS：`commands.honeyResumeInput()`
- 注册：已注册；capability：已授权

### `honey_picker_ready`

（源码无文档注释）

- TS：`commands.honeyPickerReady(generation: number)`
- 注册：已注册；capability：已授权

### `honey_open_region_picker`

Opens or focuses Honey's transparent multi-monitor Region Picker overlay (`WDA_EXCLUDEFROMCAPTURE`).

- TS：`commands.honeyOpenRegionPicker()`
- 注册：已注册；capability：已授权

### `honey_confirm_region_selection`

Binds a dragged physical screen region to the underlying external HWND/PID and closes the overlay.

- TS：`commands.honeyConfirmRegionSelection(rect: ScreenRect)`
- 注册：已注册；capability：已授权

### `honey_confirm_logical_region_selection`

Converts CSS/logical picker coordinates into physical pixels, binds the external window, and closes the overlay.

- TS：`commands.honeyConfirmLogicalRegionSelection(selection: LogicalSelectionRect, targetHwnd: number | null)`
- 注册：已注册；capability：已授权

### `honey_close_region_picker`

Closes Honey's transparent Region Picker overlay window without clearing the active region lock.

- TS：`commands.honeyCloseRegionPicker()`
- 注册：已注册；capability：已授权

### `honey_clear_region_lock`

Clears the active hardware region lock and dismisses the transparent overlay if open.

- TS：`commands.honeyClearRegionLock()`
- 注册：已注册；capability：已授权

### `honey_get_active_region_lock`

Returns the active hardware region lock metadata, if a region is currently bound.

- TS：`commands.honeyGetActiveRegionLock()`
- 注册：已注册；capability：已授权

### `honey_capture_region_snapshot`

Re-anchors the active region lock against the live window and refreshes its cropped PNG snapshot.

- TS：`commands.honeyCaptureRegionSnapshot()`
- 注册：已注册；capability：已授权

### `honey_inspect_region_uia`

Inspects live UIA elements strictly within the bound `allowed_rect` for a given `lock_id`.

- TS：`commands.honeyInspectRegionUia(lockId: string)`
- 注册：已注册；capability：已授权

### `honey_issue_impulse_consent_token`

Issues a short-lived, single-use consent grant authorizing lockless Impulse Mode execution.

- TS：`commands.honeyIssueImpulseConsentToken(taskSummary: string, targetHwnd: number | null)`
- 注册：已注册；capability：已授权

### `honey_execute_guarded_action`

Executes a single desktop action through Honey's 4-step hard bounds interceptor, Single-Writer Mutex, and 3-failure circuit breaker (`SPEC-M2` 3.2 & 3.3), or via a validated single-use Impulse consent token against a non-self external window.

- TS：`commands.honeyExecuteGuardedAction(request: GuardedActionRequest)`
- 注册：已注册；capability：已授权

### `honey_read_capture_preview`

Reads a PNG capture screenshot jailed strictly inside `state.data_dir()/captures` as a data URL for UI `<img>` display.

- TS：`commands.honeyReadCapturePreview(filePath: string)`
- 注册：已注册；capability：已授权

### `honey_invoke_ecosystem_bridge`

Invokes a whitelisted, user-audited closed-source native plugin/COM bridge command.

- TS：`commands.honeyInvokeEcosystemBridge(request: EcosystemBridgeRequest)`
- 注册：已注册；capability：已授权

### `honey_create_workflow_draft`

Creates a new `draft` workflow snapshot bound to a software asset and active region lock.

- TS：`commands.honeyCreateWorkflowDraft(input: CreateWorkflowInput)`
- 注册：已注册；capability：已授权

### `honey_update_workflow_step`

Updates a workflow step and atomically increments the parent workflow's `revision`.

- TS：`commands.honeyUpdateWorkflowStep(stepId: string, patch: WorkflowStepPatch)`
- 注册：已注册；capability：已授权

### `honey_add_workflow_step`

Inserts a new step at `step.step_index`, normalizes indices `1..=N`, increments `revision`, and re-validates DAG if `Solidified`.

- TS：`commands.honeyAddWorkflowStep(workflowId: string, step: WorkflowStepInput)`
- 注册：已注册；capability：已授权

### `honey_delete_workflow_step`

Deletes a workflow step (blocking 0-step solidified workflows), re-numbers `1..=N`, increments `revision`, and re-validates DAG if `Solidified`.

- TS：`commands.honeyDeleteWorkflowStep(stepId: string)`
- 注册：已注册；capability：已授权

### `honey_reorder_workflow_steps`

Reorders all workflow steps using an exact bijection of step IDs, increments `revision`, and re-validates DAG if `Solidified`.

- TS：`commands.honeyReorderWorkflowSteps(workflowId: string, orderedStepIds: string[])`
- 注册：已注册；capability：已授权

### `honey_solidify_workflow`

Validates DAG topology (`petgraph`) and transitions a `draft` workflow into `solidified`.

- TS：`commands.honeySolidifyWorkflow(workflowId: string)`
- 注册：已注册；capability：已授权

### `honey_list_workflows`

Lists workflow summaries optionally filtered by `softwareId` and `status`.

- TS：`commands.honeyListWorkflows(softwareId: string | null, status: string | null)`
- 注册：已注册；capability：已授权

### `honey_get_workflow_detail`

Fetches a full workflow snapshot including ordered steps and locked region metadata.

- TS：`commands.honeyGetWorkflowDetail(workflowId: string)`
- 注册：已注册；capability：已授权

### `honey_rebind_workflow_region`

Rebinds a workflow's persisted region lock to the currently active Rust-verified lock (`C1`).

- TS：`commands.honeyRebindWorkflowRegion(workflowId: string, lockId: string)`
- 注册：已注册；capability：已授权

### `honey_replay_workflow`

Runs a `solidified` workflow deterministically (0 LLM calls) under M2 region bounds and streams step progress updates via Tauri Event `honey://replay-progress`.

- TS：`commands.honeyReplayWorkflow(workflowId: string, opts: ReplayOptions)`
- 注册：已注册；capability：已授权

### `honey_resume_replay`

Resumes a paused `蓄势待发` replay run (`Confirm`, `Skip`, or `RetryFromStep`) (`C2`).

- TS：`commands.honeyResumeReplay(runId: string, decision: ReplayResumeDecision)`
- 注册：已注册；capability：已授权

### `honey_list_audit_events`

Lists recent append-only Honey audit events (`R7`).

- TS：`commands.honeyListAuditEvents(limit: number | null)`
- 注册：已注册；capability：已授权

### `honey_reset_circuit`

Manually resets the per-target circuit breaker (`R11`).

- TS：`commands.honeyResetCircuit(targetHwnd: number)`
- 注册：已注册；capability：已授权

### `honey_replay_status`

Reads the live or persisted replay status without exposing lock data or screenshots.

- TS：`commands.honeyReplayStatus(runId: string)`
- 注册：已注册；capability：已授权

### `honey_get_replay_run`

Queries a full replay run record by `runId`, including revision, before/after evidence, and step journal (`M5-2`).

- TS：`commands.honeyGetReplayRun(runId: string)`
- 注册：已注册；capability：已授权

### `honey_cancel_replay`

Cancels an active `蓄势待发` replay run cleanly; the background runner releases the lock on exit (`R12`).

- TS：`commands.honeyCancelReplay(runId: string)`
- 注册：已注册；capability：已授权
