CREATE TABLE pending_software_cleanup (software_id TEXT NOT NULL PRIMARY KEY);
CREATE UNIQUE INDEX idx_m5_nodes_owner ON capability_nodes(software_id,id);
CREATE UNIQUE INDEX idx_m5_chunks_owner ON doc_chunks(software_id,id);
CREATE UNIQUE INDEX idx_m5_workflows_owner ON workflows(software_id,id);

-- 1. 建档串行队列与五步状态机（单活跃互斥）
CREATE TABLE IF NOT EXISTS onboarding_queue (
    id                 TEXT NOT NULL PRIMARY KEY,
    software_id        TEXT NOT NULL UNIQUE REFERENCES software_assets(id) ON DELETE CASCADE,
    queue_order        INTEGER NOT NULL UNIQUE CHECK(queue_order > 0),
    generation         INTEGER NOT NULL DEFAULT 1 CHECK(generation > 0),
    current_step       INTEGER NOT NULL DEFAULT 2 CHECK(current_step BETWEEN 2 AND 5),
    queue_status       TEXT NOT NULL CHECK(queue_status IN ('queued', 'active', 'paused', 'completed', 'aborted')),                   -- 'queued' | 'active' | 'paused' | 'completed' | 'aborted'
    step1_state        TEXT NOT NULL DEFAULT 'approved' CHECK(step1_state = 'approved'),
    step2_state        TEXT NOT NULL DEFAULT 'pending' CHECK(step2_state IN ('pending', 'running', 'awaiting_adoption', 'approved')), -- 'pending' | 'running' | 'awaiting_adoption' | 'approved'
    step3_state        TEXT NOT NULL DEFAULT 'pending' CHECK(step3_state IN ('pending', 'awaiting_launch_confirm', 'awaiting_review', 'approved')), -- 'pending' | 'awaiting_launch_confirm' | 'awaiting_review' | 'approved'
    step4_state        TEXT NOT NULL DEFAULT 'pending' CHECK(step4_state IN ('pending', 'traversing', 'completed')), -- 'pending' | 'traversing' | 'completed'
    step5_state        TEXT NOT NULL DEFAULT 'pending' CHECK(step5_state IN ('pending', 'awaiting_calibration', 'approved')), -- 'pending' | 'awaiting_calibration' | 'approved'
    version_discrepancy_json TEXT,                      -- 第 1 步非注册表来源与注册表版本差异记录
    started_at_ms      INTEGER,
    completed_at_ms    INTEGER,
    updated_at_ms      INTEGER NOT NULL,
    CHECK (queue_status <> 'active' OR started_at_ms IS NOT NULL),
    CHECK ((current_step > 2) = (step2_state = 'approved')),
    CHECK ((current_step > 3) = (step3_state = 'approved')),
    CHECK ((current_step > 4) = (step4_state = 'completed')),
    CHECK (current_step >= 3 OR step3_state = 'pending'),
    CHECK (current_step >= 4 OR step4_state = 'pending'),
    CHECK (current_step >= 5 OR step5_state = 'pending'),
    CHECK ((queue_status = 'completed') = (step5_state = 'approved')),
    CHECK ((queue_status = 'completed') = (completed_at_ms IS NOT NULL)),
    CHECK (queue_status <> 'queued' OR (current_step = 2 AND step2_state = 'pending'))
);

-- 强制数据库层最多只有 1 条 active 建档任务（防多窗口抢焦点）
CREATE UNIQUE INDEX IF NOT EXISTS idx_onboarding_single_active
    ON onboarding_queue(queue_status)
    WHERE queue_status = 'active';

-- 2. 第 2B 步开放接口调研与实跑证据表
CREATE TABLE IF NOT EXISTS interface_probes (
    id                   TEXT NOT NULL PRIMARY KEY,
    software_id          TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
    interface_kind       TEXT NOT NULL CHECK(interface_kind IN ('rest', 'sdk', 'com', 'cli', 'macro', 'plugin', 'uia')),                 -- 'rest' | 'sdk' | 'com' | 'cli' | 'macro' | 'plugin' | 'uia'
    identifier           TEXT NOT NULL,                 -- e.g. ProgID / CLI path / Endpoint / UIA root
    probe_stage          TEXT NOT NULL CHECK(probe_stage IN ('builtin_static', 'agent_live_readonly')),                 -- 'builtin_static' | 'agent_live_readonly'
    probe_command_json   TEXT NOT NULL,                 -- 待审批或已审批的只读探测描述
    approved_command_sha256 TEXT,
    human_approved_probe INTEGER NOT NULL DEFAULT 0 CHECK(human_approved_probe IN (0,1)),    -- 0=未批准执行, 1=已批准执行
    verification_status  TEXT NOT NULL CHECK(verification_status IN ('untested', 'verified_ok', 'verified_failed', 'doc_only')),                 -- 'untested' | 'verified_ok' | 'verified_failed' | 'doc_only'
    evidence_exit_code   INTEGER,
    evidence_excerpt     TEXT,                          -- 实跑输出摘要（非 Base64 大文本）
    evidence_sha256      TEXT,                          -- 落盘证据文件 SHA-256
    evidence_file_path   TEXT,                          -- softwares/<id>/docs_cache/probes/...
    adoption_status      TEXT NOT NULL DEFAULT 'pending' CHECK(adoption_status IN ('pending', 'adopted', 'reference_only', 'rejected')), -- 'pending' | 'adopted' | 'reference_only' | 'rejected'
    adoption_note        TEXT,
    created_at_ms        INTEGER NOT NULL,
    updated_at_ms        INTEGER NOT NULL,
    CHECK ((human_approved_probe = 1 AND approved_command_sha256 IS NOT NULL AND length(approved_command_sha256) = 64)
        OR (human_approved_probe = 0 AND approved_command_sha256 IS NULL)),
    CHECK (verification_status <> 'verified_ok' OR (probe_stage = 'agent_live_readonly' AND human_approved_probe = 1
        AND evidence_exit_code IS 0 AND length(trim(coalesce(evidence_excerpt,''))) > 0
        AND length(coalesce(evidence_sha256,'')) = 64 AND length(coalesce(evidence_file_path,'')) > 0))
);

CREATE INDEX IF NOT EXISTS idx_interface_probes_software
    ON interface_probes(software_id, adoption_status);

-- 3. 第 2C 步社区自动化脚本调研与静态审计表
CREATE TABLE IF NOT EXISTS community_scripts (
    id                      TEXT NOT NULL PRIMARY KEY,
    software_id             TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
    source_platform         TEXT NOT NULL CHECK(source_platform IN ('github', 'ahk', 'official_forum', 'rpa_market', 'other')),              -- 'github' | 'ahk' | 'official_forum' | 'rpa_market' | 'other'
    source_url              TEXT NOT NULL,
    title                   TEXT NOT NULL,
    coverage_summary        TEXT NOT NULL DEFAULT '',
    license                 TEXT NOT NULL DEFAULT 'unknown',
    maintenance_status      TEXT NOT NULL DEFAULT 'unknown' CHECK(maintenance_status IN ('active', 'stale', 'archived', 'unknown')), -- 'active' | 'stale' | 'archived' | 'unknown'
    trust_rating            TEXT NOT NULL DEFAULT 'unreviewed' CHECK(trust_rating IN ('low', 'medium', 'high', 'unreviewed')), -- 'low' | 'medium' | 'high' | 'unreviewed'
    static_audit_json       TEXT NOT NULL,              -- 文件/注册表/网络/进程写入静态扫描命中项
    local_snapshot_path     TEXT,
    pinned_sha256           TEXT,                       -- 仅直调授权时锁定
    adoption_status         TEXT NOT NULL DEFAULT 'pending' CHECK(adoption_status IN ('pending', 'reference_only', 'recipe_only', 'direct_exec_authorized', 'rejected')), -- 'pending' | 'reference_only' | 'recipe_only' | 'direct_exec_authorized' | 'rejected'
    direct_exec_authorized  INTEGER NOT NULL DEFAULT 0 CHECK(direct_exec_authorized IN (0,1)), -- 必须显式二次授权且 pinned_sha256 非空
    reviewed_by_human_at_ms INTEGER,
    created_at_ms           INTEGER NOT NULL,
    updated_at_ms           INTEGER NOT NULL,
    CHECK ((direct_exec_authorized = 1) = (adoption_status = 'direct_exec_authorized')),
    CHECK (direct_exec_authorized = 0 OR (length(coalesce(pinned_sha256,'')) = 64
        AND reviewed_by_human_at_ms IS NOT NULL AND length(coalesce(local_snapshot_path,'')) > 0))
);

CREATE INDEX IF NOT EXISTS idx_community_scripts_software
    ON community_scripts(software_id, adoption_status);

-- 4. 扩展既有 doc_chunks 元数据（统一 2A/2B/2C 入库溯源）
ALTER TABLE doc_chunks ADD COLUMN doc_category TEXT NOT NULL DEFAULT 'manual' CHECK(doc_category IN ('manual', 'interface_probe', 'community_script'));     -- 'manual' | 'interface_probe' | 'community_script'
ALTER TABLE doc_chunks ADD COLUMN source_tier TEXT NOT NULL DEFAULT 'unknown' CHECK(source_tier IN ('unknown', 'local', 'official', 'third_party_confirmed', 'community'));       -- 'unknown' | 'local' | 'official' | 'third_party_confirmed' | 'community'
ALTER TABLE doc_chunks ADD COLUMN citation_ref TEXT NOT NULL DEFAULT '';           -- 章节/页码/URL/命令引用
ALTER TABLE doc_chunks ADD COLUMN adoption_status TEXT NOT NULL DEFAULT 'pending' CHECK(adoption_status IN ('pending', 'adopted', 'reference_only', 'rejected')); -- 'pending' | 'adopted' | 'reference_only' | 'rejected'

-- 5. 第 3 步界面结构库：软件 -> 窗口 -> 语义区域 -> 基准快照
CREATE TABLE IF NOT EXISTS window_structures (
    id                 TEXT NOT NULL PRIMARY KEY,
    software_id        TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
    window_key         TEXT NOT NULL,                   -- 规范化窗口标识（class/role/title pattern）
    window_title_sample TEXT NOT NULL,
    launch_instruction TEXT NOT NULL DEFAULT '',        -- 如「如何打开软件」说明
    launch_confirmed   INTEGER NOT NULL CHECK(launch_confirmed IN (0,1)),      -- 人工关口 2 确认状态
    baseline_snapshot_path TEXT NOT NULL,               -- softwares/<id>/snapshots/...png
    baseline_snapshot_sha256 TEXT NOT NULL,
    dpi_scale          REAL NOT NULL DEFAULT 1.0,
    window_width_px    INTEGER NOT NULL,
    window_height_px   INTEGER NOT NULL,
    uia_completeness   TEXT NOT NULL CHECK(uia_completeness IN ('complete', 'partial', 'degraded')),                   -- 'complete' | 'partial' | 'degraded'
    auto_narrowed_by_2b INTEGER NOT NULL DEFAULT 0 CHECK(auto_narrowed_by_2b IN (0,1)),     -- 1=因接口/UIA 完整已缩减人工框选范围
    reviewed_at_ms     INTEGER NOT NULL,
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL,
    UNIQUE(software_id, id),
    CHECK(launch_confirmed = 1 AND reviewed_at_ms IS NOT NULL),
    UNIQUE(software_id, window_key)
);

CREATE TABLE IF NOT EXISTS semantic_regions (
    id                 TEXT NOT NULL PRIMARY KEY,
    software_id        TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
    window_structure_id TEXT NOT NULL,
    region_name        TEXT NOT NULL,
    region_purpose     TEXT NOT NULL CHECK(region_purpose IN ('nav_tree', 'menu_bar', 'toolbar', 'ribbon', 'workspace', 'status_bar', 'dialog', 'other')),                   -- 'nav_tree' | 'menu_bar' | 'toolbar' | 'ribbon' | 'workspace' | 'status_bar' | 'dialog' | 'other'
    relative_x         INTEGER NOT NULL,
    relative_y         INTEGER NOT NULL,
    width              INTEGER NOT NULL,
    height             INTEGER NOT NULL,
    recognition_source TEXT NOT NULL CHECK(recognition_source IN ('uia_auto', 'vlm_fallback', 'human_drawn', 'human_adjusted')),                   -- 'uia_auto' | 'vlm_fallback' | 'human_drawn' | 'human_adjusted'
    collapsed_by_interface INTEGER NOT NULL DEFAULT 0 CHECK(collapsed_by_interface IN (0,1)),  -- 1=2B 已实测直达，无需人工框选
    snapshot_crop_path TEXT NOT NULL,
    snapshot_crop_sha256 TEXT NOT NULL,
    human_verified     INTEGER NOT NULL DEFAULT 0 CHECK(human_verified IN (0,1)),
    updated_at_ms      INTEGER NOT NULL,
    UNIQUE(software_id, id),
    FOREIGN KEY (software_id,window_structure_id) REFERENCES window_structures(software_id,id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_semantic_regions_window
    ON semantic_regions(window_structure_id);

-- 6. 第 4 步可复用声明式脚本库（按功能路径唯一索引）
CREATE TABLE IF NOT EXISTS capability_scripts (
    id                 TEXT NOT NULL PRIMARY KEY,
    software_id        TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
    capability_node_id TEXT REFERENCES capability_nodes(id) ON DELETE SET NULL,
    feature_path       TEXT NOT NULL,                   -- 规范化功能路径，如 "文件 > 导出 > PDF"
    primary_channel    TEXT NOT NULL CHECK(primary_channel IN ('official_api', 'cli', 'macro', 'uia', 'image_template')),                   -- 'official_api' | 'cli' | 'macro' | 'uia' | 'image_template'
    fallback_stack_json TEXT NOT NULL,                  -- 按优先级排序的通道数组（JSON）
    bound_region_id    TEXT, -- image_template 必非空
    bound_snapshot_sha256 TEXT,                         -- image_template 必非空
    risk_level         TEXT NOT NULL DEFAULT 'safe' CHECK(risk_level IN ('container', 'safe', 'destructive_blocked')),    -- 'container' | 'safe' | 'destructive_blocked'
    verification_state TEXT NOT NULL DEFAULT 'unverified' CHECK(verification_state IN ('unverified', 'static_indexed', 'live_verified')), -- 'unverified' | 'static_indexed' | 'live_verified'
    script_json_path   TEXT NOT NULL,                   -- 镜像文件 softwares/<id>/scripts/<slug>.json
    script_sha256      TEXT NOT NULL,
    linked_workflow_id TEXT REFERENCES workflows(id) ON DELETE SET NULL,
    revision           INTEGER NOT NULL DEFAULT 1,
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL,
    FOREIGN KEY (software_id,bound_region_id) REFERENCES semantic_regions(software_id,id) ON DELETE RESTRICT,
    FOREIGN KEY (software_id,capability_node_id) REFERENCES capability_nodes(software_id,id),
    FOREIGN KEY (software_id,linked_workflow_id) REFERENCES workflows(software_id,id),
    CHECK(primary_channel <> 'image_template' OR (bound_region_id IS NOT NULL AND length(coalesce(bound_snapshot_sha256,''))=64)),
    UNIQUE(software_id, feature_path)
);

CREATE INDEX IF NOT EXISTS idx_capability_scripts_software
    ON capability_scripts(software_id, primary_channel);

-- 7. 第 5 步零幻觉功能台账表
CREATE TABLE IF NOT EXISTS capability_ledger_entries (
    id                   TEXT NOT NULL PRIMARY KEY,
    software_id          TEXT NOT NULL REFERENCES software_assets(id) ON DELETE CASCADE,
    capability_node_id   TEXT NOT NULL UNIQUE REFERENCES capability_nodes(id) ON DELETE CASCADE,
    feature_name         TEXT NOT NULL,
    entry_path           TEXT NOT NULL,                 -- 入口路径
    description          TEXT NOT NULL DEFAULT '',      -- 无有效出处时强制为空串
    impl_channel         TEXT NOT NULL CHECK(impl_channel IN ('interface', 'ui_uia', 'ui_image', 'unmapped')),                 -- 'interface' | 'ui_uia' | 'ui_image' | 'unmapped'
    annotation_source    TEXT NOT NULL DEFAULT 'pending_human_calibration' CHECK(annotation_source IN ('doc_verified', 'human_annotated', 'pending_human_calibration')), -- 'doc_verified' | 'human_annotated' | 'pending_human_calibration'
    doc_chunk_id         TEXT,
    citation_ref         TEXT NOT NULL DEFAULT '',      -- 出处（文件名/章节/页码/官方 URL）
    evidence_excerpt     TEXT NOT NULL DEFAULT '',      -- 原文佐证片段（doc_verified 必为 chunk 子串）
    review_status        TEXT NOT NULL DEFAULT 'pending_human_calibration' CHECK(review_status IN ('pending_human_calibration', 'verified')), -- 'pending_human_calibration' | 'verified'
    updated_at_ms        INTEGER NOT NULL,
    FOREIGN KEY (software_id,capability_node_id) REFERENCES capability_nodes(software_id,id) ON DELETE CASCADE,
    FOREIGN KEY (software_id,doc_chunk_id) REFERENCES doc_chunks(software_id,id),
    CHECK (annotation_source='doc_verified' OR doc_chunk_id IS NULL),
    CHECK ((annotation_source='pending_human_calibration' AND description='' AND review_status='pending_human_calibration')
        OR (annotation_source='human_annotated' AND review_status='verified')
        OR (annotation_source='doc_verified' AND review_status='verified' AND doc_chunk_id IS NOT NULL
            AND length(trim(description))>0 AND length(trim(evidence_excerpt))>0))
);

CREATE INDEX IF NOT EXISTS idx_ledger_software_status
    ON capability_ledger_entries(software_id, review_status);

CREATE TRIGGER m5_probe_changed BEFORE UPDATE OF probe_command_json ON interface_probes
WHEN NEW.probe_command_json <> OLD.probe_command_json AND
 (NEW.human_approved_probe <> 0 OR NEW.verification_status <> 'untested' OR NEW.adoption_status <> 'pending')
BEGIN SELECT RAISE(ABORT,'reset approval before editing command'); END;

CREATE TRIGGER m5_validate_doc_insert BEFORE INSERT ON capability_ledger_entries
WHEN NEW.annotation_source = 'doc_verified' AND NOT EXISTS (
 SELECT 1 FROM doc_chunks WHERE id=NEW.doc_chunk_id AND software_id=NEW.software_id
 AND source_tier IN ('local','official') AND doc_category='manual' AND adoption_status='adopted'
 AND instr(content,trim(NEW.evidence_excerpt))>0)
BEGIN SELECT RAISE(ABORT,'invalid document evidence'); END;

CREATE TRIGGER m5_validate_doc_update BEFORE UPDATE ON capability_ledger_entries
WHEN NEW.annotation_source = 'doc_verified' AND NOT EXISTS (
 SELECT 1 FROM doc_chunks WHERE id=NEW.doc_chunk_id AND software_id=NEW.software_id
 AND source_tier IN ('local','official') AND doc_category='manual' AND adoption_status='adopted'
 AND instr(content,trim(NEW.evidence_excerpt))>0)
BEGIN SELECT RAISE(ABORT,'invalid document evidence'); END;

CREATE TRIGGER m5_invalidate_delete BEFORE DELETE ON doc_chunks
BEGIN
 UPDATE capability_ledger_entries SET description='',annotation_source='pending_human_calibration',
 review_status='pending_human_calibration',doc_chunk_id=NULL,citation_ref='',evidence_excerpt=''
 WHERE doc_chunk_id=OLD.id AND annotation_source='doc_verified';
END;

CREATE TRIGGER m5_invalidate_update BEFORE UPDATE OF content,content_hash,source_tier,adoption_status,doc_category,source_file,citation_ref ON doc_chunks
BEGIN
 UPDATE capability_ledger_entries SET description='',annotation_source='pending_human_calibration',
 review_status='pending_human_calibration',doc_chunk_id=NULL,citation_ref='',evidence_excerpt=''
 WHERE doc_chunk_id=OLD.id AND annotation_source='doc_verified';
END;

CREATE INDEX idx_m5_evidence ON capability_ledger_entries(doc_chunk_id);
CREATE TRIGGER m5_block_reuse BEFORE INSERT ON software_assets
WHEN EXISTS(SELECT 1 FROM pending_software_cleanup WHERE software_id=NEW.id)
BEGIN SELECT RAISE(ABORT,'cleanup pending'); END;
CREATE TRIGGER m5_capability_nodes_insert BEFORE INSERT ON capability_nodes
WHEN EXISTS(SELECT 1 FROM capability_nodes p WHERE p.id=NEW.parent_id AND p.software_id<>NEW.software_id)
BEGIN SELECT RAISE(ABORT,'cross-software reference'); END;
CREATE TRIGGER m5_workflow_steps_insert BEFORE INSERT ON workflow_steps
WHEN EXISTS(SELECT 1 FROM workflows w JOIN capability_nodes n ON n.id=NEW.capability_node_id WHERE w.id=NEW.workflow_id AND w.software_id<>n.software_id)
BEGIN SELECT RAISE(ABORT,'cross-software reference'); END;
CREATE TRIGGER m5_capability_nodes_update BEFORE UPDATE ON capability_nodes
WHEN EXISTS(SELECT 1 FROM capability_nodes p WHERE p.id=NEW.parent_id AND p.software_id<>NEW.software_id)
BEGIN SELECT RAISE(ABORT,'cross-software reference'); END;
CREATE TRIGGER m5_workflow_steps_update BEFORE UPDATE ON workflow_steps
WHEN EXISTS(SELECT 1 FROM workflows w JOIN capability_nodes n ON n.id=NEW.capability_node_id WHERE w.id=NEW.workflow_id AND w.software_id<>n.software_id)
BEGIN SELECT RAISE(ABORT,'cross-software reference'); END;
CREATE TRIGGER m5_capability_nodes_owner BEFORE UPDATE OF software_id ON capability_nodes
WHEN NEW.software_id<>OLD.software_id
BEGIN SELECT RAISE(ABORT,'immutable software owner'); END;
CREATE TRIGGER m5_workflows_owner BEFORE UPDATE OF software_id ON workflows
WHEN NEW.software_id<>OLD.software_id
BEGIN SELECT RAISE(ABORT,'immutable software owner'); END;
