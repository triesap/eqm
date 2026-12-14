# Evidence store recovery

## Preparation

Use an authorized operator with the declared store/host permissions. Identify store version, actual linked SQLite, checkpoint owner, relevant running acquisitions/readers and archive references. Preserve backups/manifests/verification material according to configured retention and sensitivity. Do not run cleanup against a guessed path or a live product media store.

## Interrupted publication

Stop new writes or coordinate through the implemented store operation. Inspect transaction/publication state: staging only, durably installed but unindexed object, committed record with verified objects, or missing/corrupt referenced object. An unindexed object is an orphan candidate, not automatically a completed result. A committed reference with missing bytes is a reported integrity failure, not permission to synthesize evidence.

Recover or retain active staged objects using leases; reclaim only proven inactive orphans. Revalidate raw digest/semantic/attempt relationships before indexing a recovered object. Preserve immutable conflicts rather than choosing the last file seen.

Reclamation requires a selected artifact, an explicit retention class and rule,
and the store's reclamation exclusion. A failed operation can report a detached
recovery basename in private staging. Preserve that file and any competing entry
at the original name. Recheck its bytes and the index references before
restoring or resuming cleanup under the approved retention policy.
Successful descriptor-bound reclamation leaves an empty private marker.
An empty marker carries no original bytes to restore.

## Index rebuild

Before retiring an index, capture a recovery point with `StoreEvidenceIndex::capture_rebuild_manifest`. Set explicit row, manifest byte, original byte and directory entry limits. Preserve the exact returned bytes in protected recovery custody and record their raw-object digest independently. Retain the referenced immutable originals and verification material under the approved archive policy. Later index commits require a new capture to be included in the recovery point.

With an admitted empty index in a protected or disposable destination, call `StoreEvidenceIndex::rebuild_from_manifest` with those bytes, the independently recorded digest and explicit limits. Retain the old index, if available, until comparison is complete. Rebuild checks the manifest version, index version, exact original names and digests, and evidence identity. Missing or changed originals and incompatible inputs leave the destination rows unchanged.

Compare the recovered identities, campaign history, conflict records and available decision references with the retained recovery point. References recorded before specification and policy indexing recover both coordinates from their checked originals. Run separate historical verification against the original receipt and material bytes before claiming historical trust. Rebuild returns discoverability only. Promote the rebuilt index after applicable integrity, authority and native-host gates pass.

## Migration/restore

Acquire the documented exclusive migration coordination and preserve a tested backup/restore point. Reject incompatible writers. Exercise interruption/reopen and rollback/restore before production use. Keep wire/evaluator/DB versions distinct; never rewrite original signed evidence as an undocumented migration. If an older evaluator is required for historical replay, report that explicitly.

Use `prepare_index_migration` with the selected store, its exact older index version and explicit rebuild limits. While the preparation holds the store and index-owner locks, preserve `recovery_point()` in protected custody and independently confirm its digest. Pass that digest to `commit` on the preparation. Release an abandoned preparation by dropping it. After an interruption, reopen and verify which complete schema is present before retrying. To restore from the retained point, use the rebuild procedure above with an admitted empty current index and the original objects.

## Evidence of recovery

Record exact store/evaluator versions, affected object IDs, actions, commands actually used, checksum/integrity comparisons, tests, outstanding missing objects and current-acceptance impact. Resume write/GC/promotion only after appropriate owner approval. The supported native-host durability and crash-injection suite must cover the mechanism actually used.
