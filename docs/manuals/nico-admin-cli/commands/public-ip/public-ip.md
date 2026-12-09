# `nico-admin-cli public-ip`

*[Network commands](../../network.md) › **public-ip***

## NAME

nico-admin-cli-public-ip - PublicIp management

## SYNOPSIS

```text
nico-admin-cli public-ip [--extended] [--sort-by]
[-h|--help] <subcommands>
```

## DESCRIPTION

PublicIp management

## OPTIONS

`--extended`

Extended result output.

This is used by measured boot, where basic output contains just what you
probably care about, and "extended" output also dumps out all the
internal UUIDs that are used to associate instances.

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli public-ip show
nico-admin-cli public-ip show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli public-ip create --vpc-id <VPC_ID> --address 203.0.113.10/32 --name tenant-ingress
nico-admin-cli public-ip delete 12345678-1234-5678-90ab-cdef01234567
```

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./public-ip-show.md) | List PublicIps or show one by ID |
| [`create`](./public-ip-create.md) | Reserve a PublicIp on a VPC |
| [`delete`](./public-ip-delete.md) | Release a PublicIp |

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
