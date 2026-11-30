-- `delegated`: VPCs whose VRF and host switch ports are realized on the fabric
-- by an external network provider that NICo drives.
ALTER TYPE public.network_virtualization_type_t ADD VALUE 'delegated';
