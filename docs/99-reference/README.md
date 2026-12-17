# Reference

This section contains authoritative reference materials for developers working on the Irys node. These documents provide prescriptive guidance, canonical lists, and quick-lookup information that applies across the entire codebase.

## Contents

### [Versioning Strategy](./01-versioning-strategy.md)
Guidelines for versioning different categories of data structures in the node:
- **Canonical Data** - Chain-persisted data requiring strict forward-compatibility
- **Internal Runtime Data** - Ephemeral data with loose versioning via DB migrations  
- **Transient Protocol Data** - Network I/O structures requiring interop compatibility

Essential reading when designing new data structures or evolving existing ones.

### [Glossary](./02-glossary.md)
Definitions of technical terms, acronyms, and domain-specific concepts used throughout the Irys protocol and node implementation.

Quick reference for understanding terminology like:
- DA (Data Availability)
- Packing/unpacking
- Commitment types
- EMA (Exponential Moving Average)
- And more...

### [Error Codes](./03-error-codes.md)
Complete reference of error codes returned by the node, including:
- Error code ranges by component
- Error descriptions and causes
- Recommended remediation steps
- Related configuration options

### [Configuration Reference](./04-configuration-reference.md)
Comprehensive documentation of all configuration options available for the Irys node:
- Environment variables
- Config file parameters
- Command-line flags
- Default values and valid ranges
- Performance tuning recommendations

### [Tracing Guide](./05-tracing-guidelines.md)
Conventions for adding tracing to functions in the Irys codebase.

### [Authoring Hardforks](./06-authoring-hardforks.md)
Outlines the steps involved to add a hardfork to the Irys codebase.

### [Build Cache](./08-build-cache.md)
Rules that keep builds reusable across worktrees through the kache build cache, how its keys work, and how to find what made a new worktree recompile.

### [HTTP conventions](./http-conventions.md)
Portable rules for every public HTTP route: errors, names, status codes, pages and headers.

### [HTTP deviations](./http-deviations.md)
Where this node keeps a different form from those rules, and why.

### [Defect Catalogue](./defect-catalogue/README.md)
Defect classes that we found and fixed before, with a log of each instance. Reviewers check new work against it.

### [Release Process](./RELEASE_PROCESS.md)
Conceptual reference for the release process: branches, tags, image streams, atomicity, head-tracking tags, hotfixes, rollback, and the rules for authoring deployment-specific patches.

### [Release Playbook](./RELEASE_PLAYBOOK.md)
Step-by-step operator walkthrough for cutting a release — prep on `release/<major>.x`, merging forward to deployment branches, dispatching the workflow, and publishing the draft mainnet release with a custom changelog.

---

## Related Sections

- **[Architecture](../10-architecture/README.md)** - How these reference materials apply to the overall system design
- **[Domain Models](../85-domain-models/README.md)** - See how versioning strategy applies to domain models
- **[Services](../90-services/README.md)** - Message protocols follow the transient protocol data versioning guidelines

---

## Contributing

When adding new reference materials:
- Keep documents focused and scannable
- Use tables and lists for quick lookup
- Cross-reference related documentation
- Update this README with new additions
- Ensure examples are concrete and practical