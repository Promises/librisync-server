import { useMemo, useState } from 'react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { Search } from 'lucide-react';
import { accountsApi } from '../../api/endpoints';
import { keys, useProviders } from '../../api/queries';
import type { AccountView, MarketplaceProbe } from '../../api/types';
import { Button } from '../../components/Button';
import { useConfirm } from '../../components/Confirm';
import { Banner } from '../../components/Feedback';
import { Checkbox } from '../../components/Form';
import { Modal } from '../../components/Modal';
import { toast } from '../../components/Toast';
import styles from './MarketplacesDialog.module.css';

// Same wording as the app's MarketplacesCard, so both explain the setting the same way.
const INTRO =
  'Audible keeps a separate library for each marketplace. A title bought while your Amazon address was set to ' +
  "another country stays in that country's library, and LibriSync only syncs the marketplaces ticked here. " +
  'No second sign-in is needed: this account works in every marketplace.';
const NONE_FOUND = 'No other marketplace holds titles for this account.';
const NONE_CHECKED = "No marketplace could be checked. Sync this account's library to refresh its sign-in, then try again.";
const UNTICK_WARNING = "Unticking a marketplace makes its books unavailable after this account's next full sync.";

type Row = { code: string; text: string; canTick: boolean; isHome: boolean };

const plural = (n: number, one: string, many: string) => (n === 1 ? one : many);

/** One checked marketplace as a line in the list. */
function resultText(r: MarketplaceProbe): string {
  const name = r.name || r.countryCode.toUpperCase();
  switch (r.outcome) {
    case 'already_scanned':
      return `${name} — already synced by this account`;
    case 'scanned_by_another_account':
      return `${name} — already synced by ${r.claimedBy ?? 'another account'}`;
    case 'titles_found':
      return r.titleCount == null ? `${name} — has titles` : `${name} — ${r.titleCount} ${plural(r.titleCount, 'title', 'titles')}`;
    case 'empty':
      return r.titleCount === 0 ? `${name} — no titles` : `${name} — reachable, title count unknown`;
    default:
      return `${name} — could not be checked (${r.error ?? 'unknown error'})`;
  }
}

/** What a check found. A marketplace that couldn't be reached says nothing about what is in it. */
function summary(results: MarketplaceProbe[]): string {
  const found = results.filter((r) => r.outcome === 'titles_found');
  const failed = results.filter((r) => r.outcome === 'failed').length;
  const answered = results.filter((r) => r.outcome === 'titles_found' || r.outcome === 'empty').length;
  const unknown =
    failed === 0
      ? ''
      : ` ${failed} ${plural(failed, 'marketplace', 'marketplaces')} could not be checked, so what ${plural(failed, 'it holds', 'they hold')} is unknown.`;
  if (found.length === 0) return answered === 0 ? NONE_CHECKED : NONE_FOUND + unknown;
  const list = found.map((r) => (r.titleCount == null ? r.name : `${r.name} (${r.titleCount})`)).join(', ');
  const lead =
    found.length === 1
      ? `Found titles in another marketplace: ${list}. Tick it and save to include it in library syncs.`
      : `Found titles in ${found.length} other marketplaces: ${list}. Tick the ones to include in library syncs, then save.`;
  return lead + unknown;
}

/**
 * The extra Audible marketplaces an account syncs. Other marketplaces are only asked
 * when the user presses "Check": nothing probes them on its own.
 */
export function MarketplacesDialog({ account, onClose }: { account: AccountView; onClose: () => void }) {
  const client = useQueryClient();
  const confirm = useConfirm();
  const providers = useProviders();
  const saved = account.additionalMarketplaces;
  const homeCode = (account.locale ?? '').toLowerCase();

  const [ticked, setTicked] = useState<Set<string>>(() => new Set(saved));
  const [results, setResults] = useState<MarketplaceProbe[] | null>(null);

  const nameOf = useMemo(() => {
    const locales = providers.data?.find((p) => p.id === 'audible')?.locales ?? [];
    return (code: string) => locales.find((l) => l.code.toLowerCase() === code)?.name ?? code.toUpperCase();
  }, [providers.data]);

  const probe = useMutation({
    mutationFn: () => accountsApi.probeMarketplaces(account.id),
    meta: { errorTitle: 'Could not check the marketplaces' },
    onSuccess: (probed) => {
      setResults(probed);
      // Marketplaces holding titles start ticked; nothing is saved until Save.
      setTicked((current) => {
        const next = new Set(current);
        for (const r of probed) if (r.outcome === 'titles_found') next.add(r.countryCode);
        return next;
      });
    },
  });

  const save = useMutation({
    mutationFn: (codes: string[]) => accountsApi.setMarketplaces(account.id, codes),
    meta: { errorTitle: 'Could not save the marketplaces' },
    onSuccess: (view) => {
      client.setQueryData<AccountView[]>(keys.accounts, (list) => list?.map((a) => (a.id === view.id ? view : a)));
      toast.success(
        'Marketplaces saved',
        view.additionalMarketplaces.length > 0
          ? 'The next library sync reads every ticked marketplace.'
          : "The next library sync reads only this account's own marketplace.",
      );
      onClose();
    },
  });

  const homeRow: Row = {
    code: homeCode,
    text: `${homeCode ? nameOf(homeCode) : 'Home marketplace'} — this account's own marketplace`,
    canTick: false,
    isHome: true,
  };
  const rows: Row[] = results
    ? [
        homeRow,
        ...results
          .filter((r) => r.countryCode !== homeCode)
          .map((r) => ({
            code: r.countryCode,
            text: resultText(r),
            // One this account already syncs stays tickable so it can be removed.
            canTick: saved.includes(r.countryCode) || r.canAdd,
            isHome: false,
          })),
      ]
    : [homeRow, ...saved.map((code) => ({ code, text: nameOf(code), canTick: true, isHome: false }))];

  const removing = saved.filter((code) => !ticked.has(code));
  const dirty = removing.length > 0 || [...ticked].some((code) => !saved.includes(code));

  const toggle = (code: string) =>
    setTicked((current) => {
      const next = new Set(current);
      if (next.has(code)) next.delete(code);
      else next.add(code);
      return next;
    });

  const onSave = async () => {
    // Keep the stored order, then anything newly ticked in list order.
    const codes = [
      ...saved.filter((code) => ticked.has(code)),
      ...rows.filter((r) => !r.isHome && ticked.has(r.code) && !saved.includes(r.code)).map((r) => r.code),
    ];
    if (removing.length > 0) {
      const ok = await confirm({
        title: 'Stop syncing these marketplaces?',
        message: <p>{`${removing.map(nameOf).join(', ')}: ${UNTICK_WARNING}`}</p>,
        confirmLabel: 'Save',
        tone: 'warning',
      });
      if (!ok) return;
    }
    save.mutate(codes);
  };

  return (
    <Modal
      open
      onClose={onClose}
      title="Marketplaces"
      description={account.name}
      dismissible={!save.isPending}
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={save.isPending}>
            Cancel
          </Button>
          <Button variant="primary" onClick={() => void onSave()} disabled={!dirty} loading={save.isPending}>
            Save
          </Button>
        </>
      }
    >
      <div className={styles.content}>
        <p className={styles.lead}>{INTRO}</p>
        <ul className={styles.list}>
          {rows.map((row) => (
            <li key={row.code || 'home'} className={row.canTick || row.isHome ? undefined : styles.muted}>
              <Checkbox
                label={row.text}
                checked={row.isHome || ticked.has(row.code)}
                disabled={!row.canTick || save.isPending}
                onChange={() => toggle(row.code)}
              />
            </li>
          ))}
        </ul>
        {results && <p className={styles.status}>{summary(results)}</p>}
        {saved.length > 0 && <Banner tone="warning">{UNTICK_WARNING}</Banner>}
        <div>
          <Button
            variant="secondary"
            icon={<Search size={16} />}
            onClick={() => probe.mutate()}
            loading={probe.isPending}
            disabled={save.isPending}
          >
            {probe.isPending ? 'Checking marketplaces…' : 'Check other marketplaces'}
          </Button>
        </div>
      </div>
    </Modal>
  );
}
