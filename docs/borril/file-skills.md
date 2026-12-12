# File-based skills

An embedding application can load Agent Skills packages from an explicitly configured directory. Attach an individual package to an `AgentDef`, pin its instructions, or expose a reviewed catalog to an agent in one call.

## Create a skill

```text
skills/
└── review-checklist/
    ├── SKILL.md
    └── references/
        └── criteria.md
```

`skills/review-checklist/SKILL.md` contains YAML metadata followed by Markdown instructions.

```markdown
---
name: review-checklist
description: Review a document for completeness before handing it to an editor.
---

Use the [review criteria](references/criteria.md) and report any missing sections.
Separate evidence from open questions.
```

The name must match its directory. Use lowercase ASCII letters, digits, and single hyphens, with up to 64 characters. The description can use standard YAML strings and block scalars. Keep it within 1,024 characters. Borril consumes `name` and `description`; other metadata stays authoring information. The host continues to configure actual tool grants on the agent. [Agent Skills format](https://agentskills.io/specification)

## Enable it for an agent

```rust
use borril_runtime::{AgentDef, BorrilRuntime, skills::FileSkillCatalog};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let skills = FileSkillCatalog::discover("/srv/product/skills")?;
let reviewer = AgentDef::work("reviewer")
    .model("openai/gpt-6.2-sol")
    .file_skill(&skills, "review-checklist")?;

let runtime = BorrilRuntime::builder()
    .providers_from_catalog()
    .agent(reviewer)
    .build()
    .await?;
# Ok(())
# }
```

`file_skill` projects the description into the catalog and loads the detailed instructions through `borril_load_skill`. `pinned_file_skill` puts the instructions in the initial system prompt. `file_skills` selects every package in that catalog as an on-demand skill, ordered by name. Call individual selectors if the same application serves agents with different roles. Built-ins are registered for the selected template during `.build()`.

## Read resources

The loader snapshots recognized UTF-8 files under `references/` and `assets/`. The `borril_read_skill_resource` tool lists paths when called with only `skill_id`. Pass the exact relative `path` to read, then pass each returned `next_offset` as `byte_offset` until the result ends. The tool checks the agent’s selected skill set and reads snapshot values. Resource output enters the model as untrusted tool data. The loader recognizes Markdown, text, JSON, YAML, TOML, CSV, TSV, and XML. Keep executable scripts in host-managed tools and register their permissions separately.

For local deployment, point discovery at directories controlled by the host. Skill descriptions and instructions affect model behavior. Validate incoming contributions before attaching them. Configure the root explicitly for each deployment and rebuild the runtime to load edits. Multiple `FileSkillCatalog` values can be combined by selecting different packages on an `AgentDef`. Duplicate selections fail validation.

Discovery checks a maximum of 128 immediate skill directories, 16 KiB per `SKILL.md`, 64 text resources per package, 64 KiB per resource, and 8 MiB of total content. Scans stop at 8,192 entries, at most 1,024 entries in a directory, and four nested resource-directory levels. Resource paths use a 220-byte limit. Symlinked skill files and resources fail discovery, and top-level directory symlinks are skipped. Discovery reports malformed packages with the affected path.

This API runs in the embedded Rust builder. Daemon hosts can continue registering inline skill metadata and instructions over RPC. Loading filesystem packages directly from a daemon configuration or the Python SDK is a separate integration.
