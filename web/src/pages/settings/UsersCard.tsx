import { useState, type FormEvent } from 'react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { KeyRound, Trash2, UserPlus, X } from 'lucide-react';
import { invitesApi, usersApi } from '../../api/endpoints';
import { keys, useInvites, useMe, useUsers } from '../../api/queries';
import type { IssuedLink, Role, UserView } from '../../api/types';
import { BASE } from '../../base';
import { Badge } from '../../components/Badge';
import { Button } from '../../components/Button';
import { Card } from '../../components/Card';
import { useConfirm } from '../../components/Confirm';
import { CopyButton } from '../../components/CopyButton';
import { Banner, ErrorState, SkeletonRows } from '../../components/Feedback';
import { FieldRow, FormField, Select, TextInput } from '../../components/Form';
import { toast } from '../../components/Toast';
import { formatDate, formatDateTime } from '../../lib/format';
import table from '../../components/Table.module.css';
import styles from './UsersCard.module.css';

/** The link to send: the server's external URL when it knows one, else this browser's address. */
function linkFor(issued: IssuedLink): string {
  return issued.url ?? `${window.location.origin}${BASE}/invite/${issued.token}`;
}

function IssuedLinkBanner({ issued, onClose }: { issued: IssuedLink; onClose: () => void }) {
  const url = linkFor(issued);
  const reset = issued.purpose === 'reset';
  return (
    <Banner
      tone="success"
      title={reset ? `Reset link for ${issued.username ?? 'user'}` : `Invite link${issued.displayName ? ` for ${issued.displayName}` : ''}`}
      action={<Button size="sm" variant="ghost" iconOnly label="Close" icon={<X size={14} />} onClick={onClose} />}
    >
      <p>
        Send this link however you like (text, email). It works once and expires {formatDateTime(issued.expiresAt)}.
        It won't be shown again.
      </p>
      <div className={styles.linkRow}>
        <code className={styles.link}>{url}</code>
        <CopyButton text={url} label="Copy link" />
      </div>
    </Banner>
  );
}

function InviteForm({ onIssued }: { onIssued: (l: IssuedLink) => void }) {
  const client = useQueryClient();
  const [name, setName] = useState('');
  const [role, setRole] = useState<Role>('member');
  const create = useMutation({
    mutationFn: () => invitesApi.create({ role, displayName: name.trim() || undefined }),
    meta: { errorTitle: 'Could not create the invite' },
    onSuccess: (l) => {
      setName('');
      setRole('member');
      void client.invalidateQueries({ queryKey: keys.invites });
      onIssued(l);
    },
  });
  const submit = (e: FormEvent) => {
    e.preventDefault();
    create.mutate();
  };
  return (
    <form className={styles.inviteForm} onSubmit={submit}>
      <FieldRow>
        <FormField label="Name (optional)" hint="Pre-fills their display name, e.g. Mom.">
          {(p) => <TextInput {...p} value={name} onChange={(e) => setName(e.target.value)} />}
        </FormField>
        <FormField label="Role">
          {(p) => (
            <Select {...p} value={role} onChange={(e) => setRole(e.target.value as Role)}>
              <option value="member">Member: connects own accounts</option>
              <option value="admin">Admin: manages everything</option>
            </Select>
          )}
        </FormField>
      </FieldRow>
      <div>
        <Button type="submit" variant="primary" icon={<UserPlus size={16} />} loading={create.isPending}>
          Create invite link
        </Button>
      </div>
    </form>
  );
}

function UserRow({ user, onIssued }: { user: UserView; onIssued: (l: IssuedLink) => void }) {
  const client = useQueryClient();
  const confirm = useConfirm();
  const me = useMe();
  const self = user.id === me.userId;
  const refresh = () => {
    void client.invalidateQueries({ queryKey: keys.users });
    void client.invalidateQueries({ queryKey: keys.accounts });
  };
  const patch = useMutation({
    mutationFn: (body: { role?: Role; disabled?: boolean }) => usersApi.patch(user.id, body),
    meta: { errorTitle: 'Could not update the user' },
    onSuccess: refresh,
  });
  const reset = useMutation({
    mutationFn: () => usersApi.resetLink(user.id),
    meta: { errorTitle: 'Could not create a reset link' },
    onSuccess: onIssued,
  });
  const remove = useMutation({
    mutationFn: () => usersApi.remove(user.id),
    meta: { errorTitle: 'Could not delete the user' },
    onSuccess: () => {
      refresh();
      toast.success('User deleted', user.displayName || user.username);
    },
  });
  const onDisable = async () => {
    if (!user.disabled) {
      const ok = await confirm({
        title: `Disable ${user.displayName || user.username}?`,
        message: (
          <p>
            They are signed out everywhere, their paired phones stop working, and their store accounts pause. Their books
            stay in the library. You can enable them again later.
          </p>
        ),
        confirmLabel: 'Disable',
        tone: 'warning',
      });
      if (!ok) return;
    }
    patch.mutate({ disabled: !user.disabled });
  };
  const onDelete = async () => {
    const ok = await confirm({
      title: `Delete ${user.displayName || user.username}?`,
      message: (
        <p>
          Their {user.accountCount} store account{user.accountCount === 1 ? '' : 's'} move to you and keep syncing. Books
          they contributed stay in the library, still credited to them. Their paired phones are disconnected.
        </p>
      ),
      confirmLabel: 'Delete user',
      tone: 'danger',
    });
    if (ok) remove.mutate();
  };
  return (
    <tr>
      <td>
        <strong>{user.displayName || user.username}</strong>
        {user.displayName && <span className={styles.muted}> ({user.username})</span>}
        {self && <span className={styles.muted}> · you</span>}
        <div className={styles.muted}>Joined {formatDate(user.createdAt)}</div>
      </td>
      <td>
        <Select
          aria-label={`Role of ${user.username}`}
          value={user.role}
          disabled={patch.isPending}
          onChange={(e) => patch.mutate({ role: e.target.value as Role })}
        >
          <option value="member">Member</option>
          <option value="admin">Admin</option>
        </Select>
      </td>
      <td>{user.accountCount}</td>
      <td>{user.disabled ? <Badge tone="neutral">Disabled</Badge> : <Badge tone="success">Active</Badge>}</td>
      <td className={styles.actions}>
        <Button size="sm" variant="ghost" icon={<KeyRound size={14} />} onClick={() => reset.mutate()} loading={reset.isPending}>
          Reset link
        </Button>
        {!self && (
          <>
            <Button size="sm" variant="ghost" onClick={() => void onDisable()} loading={patch.isPending}>
              {user.disabled ? 'Enable' : 'Disable'}
            </Button>
            <Button size="sm" variant="ghost" iconOnly label="Delete user" icon={<Trash2 size={14} />} onClick={() => void onDelete()} loading={remove.isPending} />
          </>
        )}
      </td>
    </tr>
  );
}

/** Settings → Users (admins): the household, invites and reset links. */
export function UsersCard() {
  const client = useQueryClient();
  const users = useUsers();
  const invites = useInvites(true);
  const [issued, setIssued] = useState<IssuedLink | null>(null);
  const revoke = useMutation({
    mutationFn: invitesApi.revoke,
    meta: { errorTitle: 'Could not revoke the link' },
    onSuccess: () => void client.invalidateQueries({ queryKey: keys.invites }),
  });
  const list = (users.data ?? []).filter((u): u is UserView => 'role' in u);

  return (
    <Card
      id="users"
      title="Users"
      description="Invite family and friends. Each person connects their own store accounts; all books land in one shared library."
    >
      <div className={styles.stack}>
        {issued && <IssuedLinkBanner issued={issued} onClose={() => setIssued(null)} />}
        {users.isPending ? (
          <SkeletonRows rows={2} label="Loading users" />
        ) : users.isError ? (
          <ErrorState error={users.error} onRetry={() => void users.refetch()} />
        ) : (
          <div className={table.wrap}>
            <table className={table.table}>
              <thead>
                <tr>
                  <th>Person</th>
                  <th>Role</th>
                  <th>Accounts</th>
                  <th>Status</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                {list.map((u) => (
                  <UserRow key={u.id} user={u} onIssued={setIssued} />
                ))}
              </tbody>
            </table>
          </div>
        )}

        <h3 className={styles.subTitle}>Invite someone</h3>
        <InviteForm
          onIssued={(l) => {
            setIssued(l);
            toast.success('Invite link created');
          }}
        />

        {(invites.data?.length ?? 0) > 0 && (
          <>
            <h3 className={styles.subTitle}>Open links</h3>
            <ul className={styles.openLinks}>
              {invites.data!.map((i) => (
                <li key={i.id}>
                  <span>
                    {i.purpose === 'reset' ? `Password reset for ${i.username ?? 'user'}` : `Invite${i.displayName ? ` for ${i.displayName}` : ''} (${i.role})`}
                    <span className={styles.muted}> · expires {formatDateTime(i.expiresAt)}</span>
                  </span>
                  <Button size="sm" variant="ghost" onClick={() => revoke.mutate(i.id)} loading={revoke.isPending && revoke.variables === i.id}>
                    Revoke
                  </Button>
                </li>
              ))}
            </ul>
          </>
        )}
      </div>
    </Card>
  );
}
