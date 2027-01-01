import { useState, type FormEvent } from 'react';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { accountsApi } from '../../api/endpoints';
import { keys } from '../../api/queries';
import type { AccountView } from '../../api/types';
import { Button } from '../../components/Button';
import { FormField, TextInput } from '../../components/Form';
import { Modal } from '../../components/Modal';
import styles from './RenameDialog.module.css';

export function RenameDialog({ account, onClose }: { account: AccountView; onClose: () => void }) {
  const client = useQueryClient();
  const [name, setName] = useState(account.name);

  const rename = useMutation({
    mutationFn: () => accountsApi.patch(account.id, { name }),
    meta: { errorTitle: 'Could not rename the account' },
    onSuccess: (a) => {
      client.setQueryData<AccountView[]>(keys.accounts, (list) => list?.map((x) => (x.id === a.id ? a : x)));
      onClose();
    },
  });

  const onSubmit = (e: FormEvent) => {
    e.preventDefault();
    rename.mutate();
  };

  return (
    <Modal open onClose={onClose} title="Rename account" size="sm">
      <form className={styles.form} onSubmit={onSubmit}>
        <FormField label="Name" hint={`Leave empty to use ${account.signInName}.`}>
          {(p) => <TextInput {...p} autoFocus maxLength={60} value={name} onChange={(e) => setName(e.target.value)} />}
        </FormField>
        <Button type="submit" variant="primary" loading={rename.isPending}>
          Save
        </Button>
      </form>
    </Modal>
  );
}
