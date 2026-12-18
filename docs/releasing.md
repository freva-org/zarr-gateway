# Releasing

For maintainers. A release is a tag; the workflows do the rest.

## Once

- **PyPI**: on pypi.org, add a pending trusted publisher for the project
  `zarr-gateway`: owner `freva-org`, repository `zarr-gateway`, workflow
  `release.yml`, environment `pypi`.
- **GitHub environment**: Settings > Environments > New environment
  `pypi`. Add required reviewers to approve each upload.
- **Container image**: after the first image is pushed, make the package
  `zarr-gateway` public in the organisation's package settings and link it
  to the repository.
- **Read the Docs**: import `freva-org/zarr-gateway` on readthedocs.org.
  It builds from `.readthedocs.yaml` on every push and tag; under
  Versions, activate each release tag (or add an automation rule for
  `v*` tags).
- **Rulesets**: the nightly workflow deletes and re-creates the tag
  `nightly`; keep it out of any tag protection.

## Each release

1. Set the version in `Cargo.toml` (`[workspace.package]` and the three
   `zarr-gateway-*` entries under `[workspace.dependencies]`), then update
   the lock file and commit:

    ```bash
    cargo update --workspace
    git commit -am "Release 0.2.0"
    ```

2. Tag and push. The tag must match `Cargo.toml`, or the release stops.

    ```bash
    git tag -a v0.2.0 -m "zarr-gateway 0.2.0"
    git push origin main v0.2.0
    ```

`release.yml` then runs the whole CI, builds wheels, the sdist and binary
archives for x86_64 and aarch64, creates the GitHub release with
checksums and build provenance, uploads to PyPI (after approval) and pushes
the image. A tag with a pre-release part (`v0.2.0-rc.1`) makes a GitHub
pre-release and does not move the image's `latest`.

## conda-forge

The first time, submit `contrib/conda/recipe.yaml` to
[conda-forge/staged-recipes](https://github.com/conda-forge/staged-recipes)
as `recipes/zarr-gateway/recipe.yaml`, with the release archive's sha256:

```bash
curl -sL https://github.com/freva-org/zarr-gateway/archive/refs/tags/v0.2.0.tar.gz | sha256sum
```

Once merged, conda-forge creates `zarr-gateway-feedstock`, and its bot
opens a pull request there for every new release. The conda package links
conda-forge's HDF5 instead of the bundled one; the newest HDF5 it accepts
is set by the `hdf5-metno-sys` crate in `Cargo.lock`, so bump that crate
when conda-forge moves past it.

## Nightly builds

`nightly.yml` builds `main` every night if it changed and replaces the
`nightly` GitHub pre-release and the `nightly` image. Run it by hand from
the Actions tab to build at once.
