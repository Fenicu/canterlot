<script lang="ts">
  import VendorAvatar from '#lib/vendors/VendorAvatar.svelte';
  import { VENDOR_TITLES, type Vendor } from '#lib/vendors/vendor.js';

  let { vendor, name, size = 'row' }: { vendor: string; name: string; size?: 'row' | 'small' } = $props();
  // Незнакомый хабовый вендор рисуется буквой.
  const known = $derived(Object.hasOwn(VENDOR_TITLES, vendor) ? (vendor as Vendor) : null);
</script>

<VendorAvatar vendor={known} title={name} {size} tone="none" />
