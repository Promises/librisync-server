import { useState, type FormEvent } from 'react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { authApi } from '../../api/endpoints';
import { keys, useMe } from '../../api/queries';
import type { AuthState } from '../../api/types';
import { Button } from '../../components/Button';
import { Card } from '../../components/Card';
import { FormField, TextInput } from '../../components/Form';
import { toast } from '../../components/Toast';
import styles from './SettingsSections.module.css';

/** Your display name: shown on your accounts and on books from your library. */
export function ProfileCard() {
  const client = useQueryClient();
  const me = useMe();
  const [name, setName] = useState(me.displayName ?? '');
  const save = useMutation({
    mutationFn: () => authApi.updateProfile({ displayName: name.trim() || null }),
    meta: { errorTitle: 'Could not save your profile' },
    onSuccess: (u) => {
      client.setQueryData<AuthState>(keys.authState, (s) => (s ? { ...s, displayName: u.displayName } : s));
      void client.invalidateQueries({ queryKey: keys.accounts });
      void client.invalidateQueries({ queryKey: keys.users });
      toast.success('Profile saved');
    },
  });
  const submit = (e: FormEvent) => {
    e.preventDefault();
    save.mutate();
  };
  return (
    <Card
      id="profile"
      title="Profile"
      description={`Signed in as ${me.username ?? 'you'} (${me.role ?? 'admin'}).`}
    >
      <form className={styles.stack} onSubmit={submit}>
        <FormField label="Display name" hint="Shown to the family on your accounts and on books from your library.">
          {(p) => <TextInput {...p} autoComplete="name" value={name} placeholder={me.username ?? ''} onChange={(e) => setName(e.target.value)} />}
        </FormField>
        <div>
          <Button type="submit" loading={save.isPending}>
            Save
          </Button>
        </div>
      </form>
    </Card>
  );
}
