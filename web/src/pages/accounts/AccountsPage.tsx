import { useState } from 'react';
import { useSearchParams } from 'react-router';
import { Plus, Users } from 'lucide-react';
import { useAccounts, useMe } from '../../api/queries';
import type { AccountView } from '../../api/types';
import { Banner } from '../../components/Feedback';
import { Button } from '../../components/Button';
import { EmptyState, ErrorState, SkeletonRows } from '../../components/Feedback';
import { PageHeader } from '../../components/Navigation';
import { AccountCard } from './AccountCard';
import { AddAccountDialog, type ReauthTarget } from './AddAccountDialog';
import styles from './AccountsPage.module.css';

/** Multi-user: your accounts first, then each other person's, then shared ones. */
function groupByOwner(list: AccountView[], myId: number | null) {
  const groups = new Map<string, { title: string; mine: boolean; items: AccountView[] }>();
  for (const a of list) {
    const mine = a.owner != null && a.owner.id === myId;
    const key = mine ? 'me' : a.owner ? `u${a.owner.id}` : 'shared';
    const title = mine ? 'Your accounts' : a.owner ? `${a.owner.name}'s accounts` : 'Shared';
    if (!groups.has(key)) groups.set(key, { title, mine, items: [] });
    groups.get(key)!.items.push(a);
  }
  return [...groups.entries()]
    .sort(([ka], [kb]) => (ka === 'me' ? -1 : kb === 'me' ? 1 : ka === 'shared' ? 1 : kb === 'shared' ? -1 : 0))
    .map(([key, g]) => ({ key, ...g }));
}

export function AccountsPage() {
  const accounts = useAccounts();
  const me = useMe();
  const [params, setParams] = useSearchParams();
  const welcome = params.get('welcome') === '1';
  const [adding, setAdding] = useState(welcome);
  const [reauth, setReauth] = useState<ReauthTarget | null>(null);

  const addButton = (
    <Button variant="primary" icon={<Plus size={16} />} onClick={() => setAdding(true)}>
      Add account
    </Button>
  );

  return (
    <>
      <PageHeader
        title="Accounts"
        subtitle="Store accounts LibriSync syncs into the shared library. Connect your own; everyone can see them."
        actions={accounts.data && accounts.data.length > 0 ? addButton : undefined}
      />
      {welcome && (
        <div className={styles.welcome}>
        <Banner
          tone="info"
          title={`Welcome${me.name ? `, ${me.name}` : ''}!`}
          action={
            <Button size="sm" variant="ghost" onClick={() => setParams({}, { replace: true })}>
              Dismiss
            </Button>
          }
        >
          Connect your Audible (or Libro.fm, Chirp, Audiobooks.com) account. Your password goes to the store, not to
          this server. Your books join the shared library, credited to you. If you disconnect later, your sign-in is
          deleted and books already downloaded stay.
        </Banner>
        </div>
      )}
      {accounts.isPending ? (
        <SkeletonRows rows={3} label="Loading accounts" />
      ) : accounts.isError ? (
        <ErrorState error={accounts.error} onRetry={() => void accounts.refetch()} />
      ) : accounts.data.length === 0 ? (
        <EmptyState icon={<Users size={24} />} title="No accounts yet" action={addButton}>
          Add an Audible, Libro.fm or Chirp account to start syncing. LibriSync fetches your library straight away
          and downloads new purchases automatically. LibriVox needs no account: add it for a shelf of free
          public-domain books.
        </EmptyState>
      ) : (
        groupByOwner(accounts.data, me.userId).map((g) => (
          <section key={g.key} className={styles.group} aria-label={g.title}>
            <h2 className={styles.groupTitle}>{g.title}</h2>
            <div className={styles.grid}>
              {g.items.map((a) => (
                <AccountCard
                  key={a.id}
                  account={a}
                  onReauth={(acc) => {
                    setReauth({ provider: acc.provider, locale: acc.locale, name: acc.name });
                    setAdding(true);
                  }}
                />
              ))}
            </div>
          </section>
        ))
      )}
      <AddAccountDialog
        // A fresh dialog per target, so a re-auth never inherits the last flow's state.
        key={reauth ? `${reauth.provider}:${reauth.name}` : 'new'}
        open={adding}
        reauth={reauth}
        onClose={() => {
          setAdding(false);
          setReauth(null);
          if (welcome) setParams({}, { replace: true });
        }}
      />
    </>
  );
}
