# `nico-admin-cli public-ip delete`

*[Network commands](../../network.md) › [public-ip](./public-ip.md) › **delete***

## NAME

nico-admin-cli-public-ip-delete - Release a PublicIp

## SYNOPSIS

```text
nico-admin-cli public-ip delete [--extended] [--sort-by]
[-h|--help] <PUBLIC_IP_ID>
```

## DESCRIPTION

Release a PublicIp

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

`<PUBLIC_IP_ID>`

PublicIp to release

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
