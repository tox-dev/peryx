+++
title = "From Artifactory or Nexus"
description = "Map remote, local and group repositories to cached, hosted and virtual indexes."
weight = 2
[extra]
logos = [ "logos/jfrog.svg", "logos/sonatype.svg"]
+++

Create a cached index for each remote or proxy registry. Check that the registry serves tarballs from the same origin as
its metadata. A redirect to a separate download host needs a different upstream arrangement.

Map a local or hosted repository to a hosted index. Replace the group or virtual repository with a virtual index and set
its `write_target` to the hosted index. Check the
[team registry configuration](@/ecosystems/npm/tutorials/team-registry.md) for a complete example.

## Check for merged versions

Pick a name that exists in both the hosted and remote repositories. Compare `npm view <name> versions --json` on the old
and new routes. A hosted package in peryx hides every remote version of that name. Move any missing releases required by
lockfiles before you [switch clients](@/ecosystems/npm/migration/from-registry.md).
