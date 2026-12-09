# `nico-admin-cli public-ip show`

*[Network commands](../../network.md) › [public-ip](./public-ip.md) › **show***

## NAME

nico-admin-cli-public-ip-show - List PublicIps or show one by ID

## SYNOPSIS

```text
nico-admin-cli public-ip show [--vpc-id]
[--target-instance-id] [--state] [--extended]
[--sort-by] [-h|--help] [PUBLIC_IP_ID]
```

## DESCRIPTION

List PublicIps or show one by ID

## OPTIONS

`--vpc-id <VPC_ID>`

Filter by owning VPC

`--target-instance-id <INSTANCE_ID>`

Filter by attached instance

`--state <STATE>`

Filter by state

*Possible values:*

> - pending
>
> - ready
>
> - error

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

[*PUBLIC_IP_ID*]

PublicIp ID to show; omit to search

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
